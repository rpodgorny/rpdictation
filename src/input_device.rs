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
