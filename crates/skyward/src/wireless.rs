//! Whether this start has the wireless chip set up, as the bootloader
//! leaves it when it starts a normal boot: a phone whose bootloader skips
//! that setup for a recovery start cannot bring its WLAN up there.

use skyward_config::Wlan as Config;
use std::fs;
use std::path::Path;

/// Whether the bootloader set the wireless chip up for this start: one
/// device tree node holds the memory the chip was given, and another the
/// nonzero address the bootloader wrote. A phone whose configuration names
/// no such node always has it ready.
pub fn hardware_ready(cfg: &Config) -> bool {
    let Some(memory) = cfg.ready_dt_node.as_deref() else { return true };
    let emi = cfg.ready_dt_emi.as_deref().unwrap_or(memory);
    dt_ready(Path::new(memory), Path::new(emi))
}

/// Whether `memory` holds a `memory-region`, and `emi` an `emi-addr` that
/// is not all zeros.
fn dt_ready(memory: &Path, emi: &Path) -> bool {
    memory.join("memory-region").exists() && fs::read(emi.join("emi-addr")).is_ok_and(|addr| addr.iter().any(|&b| b != 0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_wireless_is_ready_only_with_memory_and_a_nonzero_address_elsewhere() {
        let dir = tempfile::tempdir().unwrap();
        let wifi = dir.path().join("wifi@18400000");
        let consys = dir.path().join("consys@18000000");
        fs::create_dir_all(&wifi).unwrap();
        fs::create_dir_all(&consys).unwrap();
        assert!(!dt_ready(&wifi, &consys), "neither the memory nor an address is there");
        fs::write(wifi.join("memory-region"), b"region").unwrap();
        fs::write(wifi.join("emi-addr"), [0u8; 8]).unwrap();
        fs::write(consys.join("emi-addr"), [0u8; 8]).unwrap();
        assert!(!dt_ready(&wifi, &consys), "the address is all zeros");
        fs::write(consys.join("emi-addr"), 0x1_0000_0000u64.to_be_bytes()).unwrap();
        assert!(dt_ready(&wifi, &consys), "wifi's own zero emi-addr does not matter");
        fs::remove_file(wifi.join("memory-region")).unwrap();
        assert!(!dt_ready(&wifi, &consys), "the memory region is gone");
    }

    #[test]
    fn a_configuration_with_no_node_never_finds_the_wlan_unready() {
        let cfg = skyward_config::DeviceConfig::parse(
            "[device]\ncodename = \"x\"\n[wlan]\nmodules = []\ninterface = \"wlan0\"\nsupplicant = \"/s\"\nservice = \"a/b\"\nprobe = \"http://p/\"\n",
        )
        .unwrap();
        assert!(hardware_ready(cfg.wlan.as_ref().unwrap()));
    }
}
