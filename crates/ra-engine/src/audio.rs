//! Sound output: feeds the game's mixed DirectSound buffers (the platform's
//! ring) to the sound card.
//!
//! - Linux/BSD: a PulseAudio playback stream (PulseAudio or PipeWire), on
//!   its own thread, written to whenever the server asks for data.
//! - Windows/macOS: a cpal output stream whose callback pulls the mixer.
//!
//! Failing to open audio is not fatal: the game runs silently.

use std::sync::{Arc, Mutex};

use ra_win::mixer::Ring as Mixer;

/// Keeps the output alive; dropping it stops the sound.
pub struct Output {
    #[allow(dead_code)] // held for its Drop
    inner: Box<dyn std::any::Any>,
    pub description: String,
}

fn pull(mixer: &Mutex<Mixer>, out: &mut [f32], rate: u32) {
    let mut ring = mixer.lock().unwrap_or_else(|e| e.into_inner());
    ring.rate = rate;
    ring.pull(out);
}

#[cfg(all(unix, not(any(target_os = "macos", target_os = "ios", target_os = "android"))))]
pub fn start(mixer: Arc<Mutex<Mixer>>) -> anyhow::Result<Output> {
    pulse::start(mixer)
}

#[cfg(not(all(unix, not(any(target_os = "macos", target_os = "ios", target_os = "android")))))]
pub fn start(mixer: Arc<Mutex<Mixer>>) -> anyhow::Result<Output> {
    device::start(mixer)
}

#[cfg(all(unix, not(any(target_os = "macos", target_os = "ios", target_os = "android"))))]
mod pulse {
    use std::ffi::CString;
    use std::io::BufReader;
    use std::os::unix::net::UnixStream;
    use std::sync::{Arc, Mutex};

    use anyhow::Context;
    use pulseaudio::protocol;
    use ra_win::mixer::Ring as Mixer;

    use super::{Output, pull};

    const RATE: u32 = 44_100;
    const FRAME_BYTES: u32 = 4; // stereo s16
    /// The server-side buffer we ask for: low enough that sounds start
    /// promptly, high enough to ride out a busy frame.
    const TARGET_MS: u32 = 60;

    pub fn start(mixer: Arc<Mutex<Mixer>>) -> anyhow::Result<Output> {
        let (sock, version) = connect().context("PulseAudio is not available")?;
        let stream = create_stream(sock, version)?;
        let description = format!("PulseAudio, {RATE} Hz stereo, {TARGET_MS} ms buffer");
        std::thread::Builder::new().name("audio".into()).spawn(move || {
            if let Err(e) = run(stream, mixer) {
                eprintln!("audio stopped: {e:#}");
            }
        })?;
        Ok(Output { inner: Box::new(()), description })
    }

    struct Stream {
        sock: BufReader<UnixStream>,
        version: u16,
        channel: u32,
        requested: u32,
    }

    fn connect() -> anyhow::Result<(BufReader<UnixStream>, u16)> {
        let path = pulseaudio::socket_path_from_env().context("no server socket")?;
        let mut sock = BufReader::new(UnixStream::connect(&path).with_context(|| format!("connecting to {}", path.display()))?);
        let cookie = pulseaudio::cookie_path_from_env().and_then(|p| std::fs::read(p).ok()).unwrap_or_default();
        let auth = protocol::AuthParams { version: protocol::MAX_VERSION, supports_shm: false, supports_memfd: false, cookie };
        protocol::write_command_message(sock.get_mut(), 0, &protocol::Command::Auth(auth), protocol::MAX_VERSION)?;
        let (_, reply) = protocol::read_reply_message::<protocol::AuthReply>(&mut sock, protocol::MAX_VERSION)?;
        let version = protocol::MAX_VERSION.min(reply.version);
        let mut props = protocol::Props::new();
        props.set(protocol::Prop::ApplicationName, CString::new("ra-engine").unwrap());
        protocol::write_command_message(sock.get_mut(), 1, &protocol::Command::SetClientName(props), version)?;
        protocol::read_reply_message::<protocol::SetClientNameReply>(&mut sock, version)?;
        Ok((sock, version))
    }

    fn create_stream(mut sock: BufReader<UnixStream>, version: u16) -> anyhow::Result<Stream> {
        let bytes_per_ms = RATE * FRAME_BYTES / 1000;
        let params = protocol::PlaybackStreamParams {
            sample_spec: protocol::SampleSpec { format: protocol::SampleFormat::S16Le, channels: 2, sample_rate: RATE },
            channel_map: protocol::ChannelMap::stereo(),
            cvolume: Some(protocol::ChannelVolume::norm(2)),
            sink_name: Some(protocol::DEFAULT_SINK.to_owned()),
            buffer_attr: protocol::stream::BufferAttr {
                max_length: u32::MAX,
                target_length: TARGET_MS * bytes_per_ms,
                pre_buffering: u32::MAX,
                minimum_request_length: 10 * bytes_per_ms,
                fragment_size: u32::MAX,
            },
            flags: protocol::stream::StreamFlags { adjust_latency: true, ..Default::default() },
            ..Default::default()
        };
        protocol::write_command_message(sock.get_mut(), 2, &protocol::Command::CreatePlaybackStream(params), version)?;
        let (_, info) = protocol::read_reply_message::<protocol::CreatePlaybackStreamReply>(&mut sock, version)
            .context("creating the playback stream")?;
        Ok(Stream { sock, version, channel: info.channel, requested: info.requested_bytes })
    }

    fn run(mut s: Stream, mixer: Arc<Mutex<Mixer>>) -> anyhow::Result<()> {
        let mut floats = Vec::new();
        let mut bytes = Vec::new();
        let mut write = |s: &mut Stream, len: u32| -> anyhow::Result<()> {
            let frames = (len / FRAME_BYTES) as usize;
            if frames == 0 {
                return Ok(());
            }
            floats.resize(frames * 2, 0.0);
            pull(&mixer, &mut floats, RATE);
            bytes.clear();
            bytes.extend(floats.iter().flat_map(|&x| ((x * 32767.0).round() as i16).to_le_bytes()));
            protocol::write_memblock(s.sock.get_mut(), s.channel, &bytes, 0)?;
            Ok(())
        };
        let first = s.requested;
        write(&mut s, first)?;
        loop {
            let (_, msg) = protocol::read_command_message(&mut s.sock, s.version)?;
            match msg {
                protocol::Command::Request(protocol::Request { channel, length }) if channel == s.channel => {
                    write(&mut s, length)?;
                }
                protocol::Command::Error(e) => anyhow::bail!("server error: {e:?}"),
                protocol::Command::PlaybackStreamKilled(_) => anyhow::bail!("the server closed the stream"),
                // Started, Underflow (e.g. while the game is busy) and the rest.
                _ => {}
            }
        }
    }
}

#[cfg(not(all(unix, not(any(target_os = "macos", target_os = "ios", target_os = "android")))))]
mod device {
    use std::sync::{Arc, Mutex};

    use anyhow::Context;
    use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
    use ra_win::mixer::Ring as Mixer;

    use super::{Output, pull};

    pub fn start(mixer: Arc<Mutex<Mixer>>) -> anyhow::Result<Output> {
        let host = cpal::default_host();
        let device = host.default_output_device().context("no audio output device")?;
        let supported = device.default_output_config().context("no output format")?;
        let config = supported.config();
        let (rate, channels) = (config.sample_rate, config.channels as usize);
        let mut stereo = Vec::new();
        // Mix stereo, then spread it over the device's channels.
        let mut fill = move |out: &mut [f32]| {
            let frames = out.len() / channels.max(1);
            stereo.resize(frames * 2, 0.0);
            pull(&mixer, &mut stereo, rate);
            for (f, frame) in out.chunks_mut(channels.max(1)).enumerate() {
                let (l, r) = (stereo[2 * f], stereo[2 * f + 1]);
                for (c, x) in frame.iter_mut().enumerate() {
                    *x = match (channels, c) {
                        (1, _) => (l + r) * 0.5,
                        (_, 0) => l,
                        (_, 1) => r,
                        _ => 0.0,
                    };
                }
            }
        };
        let err = |e| eprintln!("audio error: {e}");
        let stream = match supported.sample_format() {
            cpal::SampleFormat::I16 => {
                let mut buf = Vec::new();
                device.build_output_stream(
                    config,
                    move |out: &mut [i16], _: &cpal::OutputCallbackInfo| {
                        buf.resize(out.len(), 0.0);
                        fill(&mut buf);
                        for (o, &x) in out.iter_mut().zip(&buf) {
                            *o = (x * 32767.0).round() as i16;
                        }
                    },
                    err,
                    None,
                )?
            }
            _ => device.build_output_stream(
                config,
                move |out: &mut [f32], _: &cpal::OutputCallbackInfo| fill(out),
                err,
                None,
            )?,
        };
        stream.play()?;
        Ok(Output { inner: Box::new(stream), description: format!("{rate} Hz, {channels} channels") })
    }
}
