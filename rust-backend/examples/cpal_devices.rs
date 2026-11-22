//! Read-only CPAL device and input-format enumeration.
#[cfg(windows)]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    use cpal::traits::{DeviceTrait, HostTrait};
    for id in cpal::available_hosts() {
        if !matches!(id.name(), "WASAPI" | "ASIO") {
            continue;
        }
        println!("HOST {}", id.name());
        let host = cpal::host_from_id(id)?;
        for device in host.input_devices()? {
            let description = device.description()?;
            println!("DEVICE {} | {}", description.name(), device.id()?);
            match device.supported_input_configs() {
                Ok(configs) => {
                    for config in configs {
                        println!("  {:?}", config);
                    }
                }
                Err(error) => println!("  ERROR {error}"),
            }
        }
    }
    Ok(())
}

#[cfg(not(windows))]
fn main() {
    eprintln!("This application supports Windows WASAPI and ASIO input.");
}
