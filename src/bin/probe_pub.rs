//! Synthetic video publisher for MoQT.
//!
//! Publishes one track of fixed-size frames at a fixed frame rate. Each GOP
//! is one MoQT group: a key frame followed by delta frames. Every frame
//! carries its send timestamp, and every frame sent is logged to a CSV so the
//! analysis can tell lost frames from frames sent before the subscriber joined.
//!
//! Two mappings of frames to QUIC streams are compared:
//! - `group`: one subgroup (one QUIC stream) per GOP, as moq-pub does with fMP4.
//!   A lost packet holds back every later frame of the GOP (head-of-line blocking).
//! - `frame`: one subgroup per frame, so each frame travels on its own stream
//!   and a loss only delays the frame it hit.

use std::{io::Write, net, path::PathBuf, time::Duration};

use anyhow::Context;
use clap::{Parser, ValueEnum};
use moq_latency_bench::{init_tracing, now_us, FrameHeader, FrameKind};
use moq_native_ietf::quic;
use moq_transport::{
    coding::TrackNamespace,
    reexports::bytes::Bytes,
    serve::{self, Subgroup, SubgroupWriter, SubgroupsWriter},
    session::Publisher,
};
use url::Url;

#[derive(Clone, Copy, Debug, ValueEnum)]
enum Mapping {
    /// One subgroup (QUIC stream) per group of pictures.
    Group,
    /// One subgroup (QUIC stream) per frame.
    Frame,
}

#[derive(Parser)]
struct Cli {
    /// Relay URL, e.g. moqt://127.0.0.1:4443
    url: Url,

    #[arg(long, default_value = "[::]:0")]
    bind: net::SocketAddr,

    #[command(flatten)]
    tls: moq_native_ietf::tls::Args,

    #[arg(long, default_value = "bench")]
    namespace: String,

    #[arg(long, default_value = "video")]
    track: String,

    #[arg(long, value_enum, default_value = "group")]
    mapping: Mapping,

    #[arg(long, default_value_t = 30)]
    fps: u32,

    /// Frames per group (GOP length).
    #[arg(long, default_value_t = 30)]
    gop: u32,

    #[arg(long, default_value_t = 30_000)]
    key_bytes: usize,

    #[arg(long, default_value_t = 2_500)]
    delta_bytes: usize,

    /// Stop after this many seconds (0 = run until killed).
    #[arg(long, default_value_t = 0)]
    duration: u64,

    /// CSV of every frame sent: group,object,kind,size,send_us
    #[arg(long)]
    log: PathBuf,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    init_tracing();
    let cli = Cli::parse();

    let tls = cli.tls.load()?;
    let quic = quic::Endpoint::new(quic::Config::new(cli.bind, None, tls)?)?;
    let (session, _cid, transport) = quic.client.connect(&cli.url, None).await?;
    let (session, mut publisher) = Publisher::connect_with_tokens(session, transport, Vec::new())
        .await
        .context("MoQT setup failed")?;

    let (mut tracks_writer, _, tracks_reader) = serve::Tracks {
        namespace: TrackNamespace::from_utf8_path(&cli.namespace),
    }
    .produce();
    let subgroups = tracks_writer
        .create(cli.track.as_str())
        .context("track already exists")?
        .subgroups()?;

    tracing::info!(mapping = ?cli.mapping, fps = cli.fps, gop = cli.gop, "publishing");

    tokio::select! {
        res = session.run() => res.context("session error")?,
        res = publisher.publish_namespace(tracks_reader) => res.context("publish_namespace failed")?,
        res = run_frames(&cli, subgroups) => res?,
    }
    Ok(())
}

async fn run_frames(cli: &Cli, mut subgroups: SubgroupsWriter) -> anyhow::Result<()> {
    let mut log = std::io::BufWriter::new(std::fs::File::create(&cli.log)?);
    writeln!(log, "group,object,kind,size,send_us")?;

    let period = Duration::from_secs_f64(1.0 / cli.fps as f64);
    let mut ticker = tokio::time::interval(period);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Burst);
    let total_frames = cli.duration * cli.fps as u64;

    let mut group: u64 = 0;
    let mut object: u64 = 0;
    let mut gop_stream: Option<SubgroupWriter> = None;
    let mut sent: u64 = 0;

    loop {
        ticker.tick().await;
        if total_frames > 0 && sent >= total_frames {
            break;
        }

        let kind = if object == 0 {
            FrameKind::Key
        } else {
            FrameKind::Delta
        };
        let size = match kind {
            FrameKind::Key => cli.key_bytes,
            FrameKind::Delta => cli.delta_bytes,
        };
        let send_us = now_us();
        let payload = Bytes::from(
            FrameHeader {
                group,
                object,
                send_us,
                kind,
            }
            .encode(size),
        );

        match cli.mapping {
            Mapping::Group => {
                if object == 0 {
                    // Close the previous GOP's stream and open the next one.
                    if let Some(prev) = gop_stream.take() {
                        prev.finish()?;
                    }
                    gop_stream = Some(subgroups.create(Subgroup {
                        group_id: group,
                        subgroup_id: 0,
                        priority: 0,
                    })?);
                }
                gop_stream
                    .as_mut()
                    .expect("GOP stream opened at object 0")
                    .create_with_id(object, payload.len(), None)?
                    .write(payload)?;
            }
            Mapping::Frame => {
                let mut stream = subgroups.create(Subgroup {
                    group_id: group,
                    subgroup_id: object,
                    priority: 0,
                })?;
                stream
                    .create_with_id(object, payload.len(), None)?
                    .write(payload)?;
                stream.finish()?;
            }
        }

        writeln!(log, "{group},{object},{},{size},{send_us}", kind.as_char())?;
        sent += 1;
        object += 1;
        if object == cli.gop as u64 {
            object = 0;
            group += 1;
            log.flush()?;
        }
    }

    if let Some(prev) = gop_stream.take() {
        prev.finish()?;
    }
    log.flush()?;
    tracing::info!(sent, "done");
    // Give the last frames time to leave before the session is dropped.
    tokio::time::sleep(Duration::from_secs(2)).await;
    Ok(())
}
