//! Subscriber that logs when each probe frame is fully received.
//!
//! Every subgroup is read on its own task, so a stalled stream does not hold
//! back the others; that is what lets the per-frame mapping avoid
//! head-of-line blocking. A frame counts as received once its whole payload
//! has arrived, which is when a decoder could use it.

use std::{io::Write, net, path::PathBuf, time::Duration};

use anyhow::Context;
use clap::Parser;
use moq_latency_bench::{init_tracing, now_us, FrameHeader};
use moq_native_ietf::quic;
use moq_transport::{
    coding::TrackNamespace,
    serve::{self, SubgroupReader, TrackReaderMode},
    session::Subscriber,
};
use tokio::sync::mpsc;
use url::Url;

#[derive(Parser)]
struct Cli {
    /// Relay URL (or the impairment proxy in front of it).
    url: Url,

    #[arg(long, default_value = "[::]:0")]
    bind: net::SocketAddr,

    #[command(flatten)]
    tls: moq_native_ietf::tls::Args,

    #[arg(long, default_value = "bench")]
    namespace: String,

    #[arg(long, default_value = "video")]
    track: String,

    /// Stop after this many seconds.
    #[arg(long, default_value_t = 30)]
    duration: u64,

    /// CSV of every frame received: group,object,kind,size,send_us,recv_us
    #[arg(long)]
    log: PathBuf,
}

struct Received {
    header: FrameHeader,
    size: usize,
    recv_us: u64,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    init_tracing();
    let cli = Cli::parse();

    let tls = cli.tls.load()?;
    let quic = quic::Endpoint::new(quic::Config::new(cli.bind, None, tls)?)?;
    let (session, _cid, transport) = quic.client.connect(&cli.url, None).await?;
    let (session, mut subscriber) = Subscriber::connect_with_tokens(session, transport, Vec::new())
        .await
        .context("MoQT setup failed")?;

    let (track_writer, track_reader) = serve::Track::new(
        TrackNamespace::from_utf8_path(&cli.namespace),
        cli.track.clone(),
    )
    .produce();

    let (tx, rx) = mpsc::unbounded_channel::<Received>();
    let writer = tokio::spawn(write_log(cli.log.clone(), rx));
    let start_us = now_us();

    let receive = async {
        let TrackReaderMode::Subgroups(mut subgroups) = track_reader.mode().await? else {
            anyhow::bail!("expected a subgroup track");
        };
        while let Some(subgroup) = subgroups.next().await? {
            tokio::spawn(read_subgroup(subgroup, tx.clone()));
        }
        Ok(())
    };

    let outcome = tokio::time::timeout(Duration::from_secs(cli.duration), async {
        tokio::select! {
            res = session.run() => res.context("session error"),
            res = subscriber.subscribe(track_writer) => res.context("subscribe failed"),
            res = receive => res,
        }
    })
    .await;

    match outcome {
        Err(_) => tracing::info!("duration reached"),
        Ok(res) => res?,
    }
    drop(tx);
    let frames = writer.await??;
    tracing::info!(
        frames,
        seconds = (now_us() - start_us) / 1_000_000,
        "subscriber done"
    );
    Ok(())
}

async fn read_subgroup(mut subgroup: SubgroupReader, tx: mpsc::UnboundedSender<Received>) {
    let result: anyhow::Result<()> = async {
        while let Some(mut object) = subgroup.next().await? {
            let payload = object.read_all().await?;
            let recv_us = now_us();
            let header = FrameHeader::decode(&payload)?;
            let _ = tx.send(Received {
                header,
                size: payload.len(),
                recv_us,
            });
        }
        Ok(())
    }
    .await;
    if let Err(err) = result {
        tracing::debug!(?err, "subgroup ended early");
    }
}

async fn write_log(
    path: PathBuf,
    mut rx: mpsc::UnboundedReceiver<Received>,
) -> anyhow::Result<u64> {
    let mut log = std::io::BufWriter::new(std::fs::File::create(path)?);
    writeln!(log, "group,object,kind,size,send_us,recv_us")?;
    let mut n = 0;
    while let Some(r) = rx.recv().await {
        let h = r.header;
        writeln!(
            log,
            "{},{},{},{},{},{}",
            h.group,
            h.object,
            h.kind.as_char(),
            r.size,
            h.send_us,
            r.recv_us
        )?;
        n += 1;
    }
    log.flush()?;
    Ok(n)
}
