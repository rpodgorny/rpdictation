use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::Duration;

use anyhow::{Context, Result};
use cpal::traits::{DeviceTrait, HostTrait};

/// Open an input stream on the first device in `device_chain` that exists and
/// accepts `config`; a device that is missing or fails to open is skipped.
/// `on_data` receives the recorded samples; it is cloned for each device
/// tried. Returns the name of the device that was opened.
pub fn open_input_stream<D>(
    device_chain: &[String],
    config: cpal::StreamConfig,
    on_data: D,
) -> Result<(String, cpal::Stream)>
where
    D: FnMut(&[f32], &cpal::InputCallbackInfo) + Clone + Send + 'static,
{
    let host = cpal::default_host();
    let mut failures = Vec::new();

    for name in device_chain {
        let device = match find_input_device(&host, name) {
            Ok(Some(device)) => device,
            Ok(None) => {
                failures.push(format!("{}: not found", name));
                continue;
            }
            Err(e) => {
                failures.push(format!("{}: {:#}", name, e));
                continue;
            }
        };

        match device.build_input_stream(
            config,
            on_data.clone(),
            move |err| eprintln!("An error occurred on stream: {}", err),
            None,
        ) {
            Ok(stream) => return Ok((name.clone(), stream)),
            Err(e) => failures.push(format!("{}: {:#}", name, e)),
        }
    }

    let available = input_devices(&host)
        .map(|devices| devices.filter_map(|d| device_name(&d)).collect::<Vec<_>>())
        .unwrap_or_default();
    anyhow::bail!(
        "No usable input device ({}). Available input devices: {}",
        failures.join("; "),
        available.join(", ")
    )
}

/// The error `open_within` gives when `open` did not finish in time.
#[derive(Debug)]
pub struct TimedOut(pub Duration);

impl std::fmt::Display for TimedOut {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "did not open within {}s", self.0.as_secs_f32())
    }
}

impl std::error::Error for TimedOut {}

/// Run `open` on a thread of its own and give up on it after `timeout`,
/// failing with `TimedOut`.
///
/// Opening an input device can block forever instead of failing: the
/// PipeWire ALSA plugin waits in snd_pcm_prepare() for the session manager
/// to link the stream, and with WirePlumber not running nothing ever does.
/// An abandoned `open` keeps its thread blocked until the process exits.
pub fn open_within<T: Send + 'static>(
    timeout: Duration,
    open: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    let (tx, rx) = mpsc::channel();
    std::thread::Builder::new()
        .name("audio-open".into())
        .spawn(move || {
            let _ = tx.send(open());
        })
        .context("Failed to start the audio open thread")?;
    match rx.recv_timeout(timeout) {
        Ok(result) => result,
        Err(RecvTimeoutError::Timeout) => Err(TimedOut(timeout).into()),
        Err(RecvTimeoutError::Disconnected) => anyhow::bail!("Audio open thread panicked"),
    }
}

/// Find the input device called `name`.
fn find_input_device(host: &cpal::Host, name: &str) -> Result<Option<cpal::Device>> {
    Ok(input_devices(host)?.find(|d| device_name(d).is_some_and(|n| n == name)))
}

/// The host's input devices, its default input device first. ALSA lists the
/// default device only when its configuration says so (e.g. pipewire-alsa
/// routing it to PipeWire); cpal still names it "default" and can open it.
fn input_devices(host: &cpal::Host) -> Result<impl Iterator<Item = cpal::Device>> {
    let listed = host
        .input_devices()
        .context("Failed to enumerate input devices")?;
    Ok(host.default_input_device().into_iter().chain(listed))
}

/// The device's ALSA PCM name (e.g. "pipewire", "default"), as `arecord -L`
/// lists it.
fn device_name(device: &cpal::Device) -> Option<String> {
    device.id().ok().map(|id| id.id().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_within_returns_what_open_returns() {
        let value = open_within(Duration::from_secs(5), || Ok(42)).unwrap();
        assert_eq!(value, 42);
    }

    #[test]
    fn open_within_passes_open_error_through() {
        let err = open_within(Duration::from_secs(5), || -> Result<()> {
            anyhow::bail!("no device")
        })
        .unwrap_err();
        assert_eq!(err.to_string(), "no device");
    }

    #[test]
    fn open_within_gives_up_on_open_that_blocks() {
        // The sender stays alive until the test ends, so `open` blocks as
        // long as open_within waits.
        let (_unblock, blocked) = mpsc::channel::<()>();
        let err = open_within(Duration::from_millis(50), move || {
            let _ = blocked.recv();
            Ok(())
        })
        .unwrap_err();
        assert!(err.is::<TimedOut>(), "unexpected error: {err:#}");
    }
}
