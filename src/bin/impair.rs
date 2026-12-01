//! A small userspace UDP impairment proxy, so QUIC can be tested over a bad
//! link on macOS, where `tc netem` does not exist.
//!
//! The client (here the subscriber) dials the proxy instead of the relay.
//! Packets from the relay to the client ("down") go through, in order:
//! 1. random loss (Bernoulli, seeded),
//! 2. a rate limiter with a drop-tail queue of `--queue-bytes`,
//! 3. a fixed one-way delay.
//!
//! Packets from the client to the relay ("up") only get `--up-delay-ms`.
//! This mirrors a netem + HTB setup on the relay-to-subscriber link.
//!
//! One client per proxy instance. Counters are written as JSON on SIGTERM or
//! Ctrl-C.

use std::{
    net::SocketAddr,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

use clap::Parser;
use tokio::{
    net::UdpSocket,
    sync::mpsc,
    time::{sleep_until, Instant},
};

/// IPv4 + UDP header bytes, counted against the rate limit.
const WIRE_OVERHEAD: usize = 28;

#[derive(Parser, Clone)]
struct Cli {
    #[arg(long, default_value = "127.0.0.1:5443")]
    listen: SocketAddr,

    #[arg(long, default_value = "127.0.0.1:4443")]
    target: SocketAddr,

    /// One-way delay on the relay-to-client direction.
    #[arg(long, default_value_t = 0)]
    delay_ms: u64,

    /// One-way delay on the client-to-relay direction.
    #[arg(long, default_value_t = 0)]
    up_delay_ms: u64,

    /// Packet loss on the relay-to-client direction, in percent.
    #[arg(long, default_value_t = 0.0)]
    loss: f64,

    /// Rate limit on the relay-to-client direction in kbit/s (0 = unlimited).
    #[arg(long, default_value_t = 0)]
    rate_kbit: u64,

    /// Drop-tail queue size in front of the rate limiter.
    #[arg(long, default_value_t = 100_000)]
    queue_bytes: usize,

    #[arg(long, default_value_t = 1)]
    seed: u64,

    /// Where to write the counters on exit.
    #[arg(long)]
    stats: Option<PathBuf>,
}

/// SplitMix64: tiny, fast and reproducible for a given seed.
struct SplitMix64(u64);

impl SplitMix64 {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// Uniform in [0, 1).
    fn next_f64(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 / (1u64 << 53) as f64
    }
}

#[derive(Default, Clone, Copy, Debug, PartialEq)]
struct Counters {
    forwarded: u64,
    lost: u64,
    queue_dropped: u64,
    bytes_forwarded: u64,
}

/// Decides, for each packet, whether it is dropped and when it leaves.
struct Shaper {
    delay: Duration,
    loss: f64,
    rate_bps: Option<f64>,
    queue_bytes: usize,
    next_free: Option<Instant>,
    rng: SplitMix64,
    counters: Counters,
}

impl Shaper {
    fn new(
        delay: Duration,
        loss_percent: f64,
        rate_kbit: u64,
        queue_bytes: usize,
        seed: u64,
    ) -> Self {
        Self {
            delay,
            loss: loss_percent / 100.0,
            rate_bps: (rate_kbit > 0).then_some(rate_kbit as f64 * 1000.0),
            queue_bytes,
            next_free: None,
            rng: SplitMix64(seed),
            counters: Counters::default(),
        }
    }

    /// Returns the delivery time, or `None` if the packet is dropped.
    fn admit(&mut self, len: usize, now: Instant) -> Option<Instant> {
        if self.loss > 0.0 && self.rng.next_f64() < self.loss {
            self.counters.lost += 1;
            return None;
        }

        let mut depart = now;
        if let Some(rate) = self.rate_bps {
            let wire = (len + WIRE_OVERHEAD) as f64;
            let start = self.next_free.map_or(now, |t| t.max(now));
            // Bytes still waiting ahead of this packet.
            let backlog = (start - now).as_secs_f64() * rate / 8.0;
            if backlog + wire > self.queue_bytes as f64 {
                self.counters.queue_dropped += 1;
                return None;
            }
            depart = start + Duration::from_secs_f64(wire * 8.0 / rate);
            self.next_free = Some(depart);
        }

        self.counters.forwarded += 1;
        self.counters.bytes_forwarded += len as u64;
        Some(depart + self.delay)
    }
}

type Outbox = mpsc::UnboundedSender<(Instant, Vec<u8>)>;

/// Sends each packet at its delivery time. Delivery times are non-decreasing
/// (FIFO queue, fixed delay), so a plain channel keeps them in order.
fn spawn_sender(
    socket: Arc<UdpSocket>,
    dest: Arc<Mutex<Option<SocketAddr>>>,
    connected: bool,
) -> Outbox {
    let (tx, mut rx) = mpsc::unbounded_channel::<(Instant, Vec<u8>)>();
    tokio::spawn(async move {
        while let Some((at, packet)) = rx.recv().await {
            sleep_until(at).await;
            let res = if connected {
                socket.send(&packet).await
            } else {
                let addr = *dest.lock().unwrap();
                match addr {
                    Some(addr) => socket.send_to(&packet, addr).await,
                    None => continue,
                }
            };
            if let Err(err) = res {
                tracing::debug!(?err, "send failed");
            }
        }
    });
    tx
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    moq_latency_bench::init_tracing();
    let cli = Cli::parse();

    let front = Arc::new(UdpSocket::bind(cli.listen).await?);
    let back = Arc::new(UdpSocket::bind("127.0.0.1:0").await?);
    back.connect(cli.target).await?;
    let client: Arc<Mutex<Option<SocketAddr>>> = Arc::new(Mutex::new(None));

    let up_out = spawn_sender(back.clone(), client.clone(), true);
    let down_out = spawn_sender(front.clone(), client.clone(), false);

    let down = Arc::new(Mutex::new(Shaper::new(
        Duration::from_millis(cli.delay_ms),
        cli.loss,
        cli.rate_kbit,
        cli.queue_bytes,
        cli.seed,
    )));
    let up = Arc::new(Mutex::new(Shaper::new(
        Duration::from_millis(cli.up_delay_ms),
        0.0,
        0,
        usize::MAX,
        cli.seed ^ 0xA5A5,
    )));

    tracing::info!(
        listen = %cli.listen, target = %cli.target, delay_ms = cli.delay_ms,
        loss = cli.loss, rate_kbit = cli.rate_kbit, queue_bytes = cli.queue_bytes,
        "impairment proxy ready"
    );

    let upstream = {
        let (front, client, up) = (front.clone(), client.clone(), up.clone());
        async move {
            let mut buf = vec![0u8; 65_536];
            loop {
                let (n, from) = front.recv_from(&mut buf).await?;
                *client.lock().unwrap() = Some(from);
                if let Some(at) = up.lock().unwrap().admit(n, Instant::now()) {
                    let _ = up_out.send((at, buf[..n].to_vec()));
                }
            }
            #[allow(unreachable_code)]
            Ok::<(), anyhow::Error>(())
        }
    };

    let downstream = {
        let (back, down) = (back.clone(), down.clone());
        async move {
            let mut buf = vec![0u8; 65_536];
            loop {
                let n = back.recv(&mut buf).await?;
                if let Some(at) = down.lock().unwrap().admit(n, Instant::now()) {
                    let _ = down_out.send((at, buf[..n].to_vec()));
                }
            }
            #[allow(unreachable_code)]
            Ok::<(), anyhow::Error>(())
        }
    };

    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    tokio::select! {
        res = upstream => res?,
        res = downstream => res?,
        _ = tokio::signal::ctrl_c() => {},
        _ = term.recv() => {},
    }

    let c = down.lock().unwrap().counters;
    let json = format!(
        "{{\"down_forwarded\":{},\"down_lost\":{},\"down_queue_dropped\":{},\"down_bytes\":{}}}\n",
        c.forwarded, c.lost, c.queue_dropped, c.bytes_forwarded
    );
    tracing::info!(stats = %json.trim(), "impairment proxy stopped");
    if let Some(path) = cli.stats {
        std::fs::write(path, json)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rate_limit_spaces_packets_and_adds_delay() {
        // 1 Mbit/s: a 1222-byte datagram (1250 on the wire) takes 10 ms.
        let mut s = Shaper::new(Duration::from_millis(50), 0.0, 1_000, 1_000_000, 1);
        let t0 = Instant::now();
        let a = s.admit(1222, t0).unwrap();
        let b = s.admit(1222, t0).unwrap();
        assert_eq!(a - t0, Duration::from_millis(60));
        assert_eq!(b - a, Duration::from_millis(10));
    }

    #[test]
    fn full_queue_drops_tail() {
        // Queue holds two packets; the third arrives while both still wait.
        let mut s = Shaper::new(Duration::ZERO, 0.0, 1_000, 2_500, 1);
        let t0 = Instant::now();
        assert!(s.admit(1222, t0).is_some());
        assert!(s.admit(1222, t0).is_some());
        assert!(s.admit(1222, t0).is_none());
        assert_eq!(s.counters.queue_dropped, 1);
    }

    #[test]
    fn loss_rate_matches_setting_and_is_reproducible() {
        let run = |seed| {
            let mut s = Shaper::new(Duration::ZERO, 2.0, 0, usize::MAX, seed);
            let t0 = Instant::now();
            for _ in 0..100_000 {
                s.admit(1200, t0);
            }
            s.counters
        };
        let c = run(42);
        let observed = c.lost as f64 / 100_000.0;
        assert!((observed - 0.02).abs() < 0.002, "observed loss {observed}");
        assert_eq!(run(42), c);
    }
}
