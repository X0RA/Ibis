use crate::devices::Device;
use std::{fs, path::Path};

fn attribute(path: &Path, name: &str) -> String {
    fs::read_to_string(path.join(name))
        .unwrap_or_default()
        .trim()
        .to_owned()
}

// Inspect descriptors without claiming the camera interface. Connected does not
// imply that the device has authorized photo access.
pub fn discover() -> Result<Vec<Device>, String> {
    let root = Path::new("/sys/bus/usb/devices");
    let entries = fs::read_dir(root).map_err(|e| format!("Could not check USB devices: {e}"))?;
    let mut devices = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let product = attribute(&path, "product");
        if product.is_empty() {
            continue;
        }
        let vendor = attribute(&path, "idVendor");
        let phone = vendor == "05ac" && (product.contains("iPhone") || product.contains("iPad"));
        let classes: Vec<String> = fs::read_dir(&path)
            .into_iter()
            .flatten()
            .flatten()
            .map(|child| attribute(&child.path(), "bInterfaceClass"))
            .collect();
        let camera = classes.iter().any(|class| class == "06");
        let storage = classes.iter().any(|class| class == "08");
        if !phone && !camera && !storage {
            continue;
        }
        let manufacturer = attribute(&path, "manufacturer");
        let name = if vendor == "04cb" && product == "USB PTP Camera" {
            "Fujifilm camera".to_owned()
        } else if !manufacturer.is_empty() && !product.starts_with(&manufacturer) && !phone {
            format!("{manufacturer} {product}")
        } else {
            product
        };
        devices.push(Device {
            locator: serde_json::json!({
                "usb": format!("/dev/bus/usb/{:03}/{:03}",
                    attribute(&path, "busnum").parse::<u32>().unwrap_or(0),
                    attribute(&path, "devnum").parse::<u32>().unwrap_or(0)),
                "serial": attribute(&path, "serial"),
                "phone": phone,
                "sysfs": fs::canonicalize(&path).unwrap_or(path.clone()).to_string_lossy(),
            })
            .to_string(),
            name,
            kind: if phone {
                "Phone / tablet"
            } else if camera {
                "Camera"
            } else {
                "USB storage"
            }
            .into(),
            phone,
        });
    }
    devices.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(devices)
}
