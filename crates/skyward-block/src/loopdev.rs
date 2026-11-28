//! Making a block device out of part of a file, which is how the bundles a
//! phone keeps its shared libraries in are opened.

use std::path::PathBuf;

/// An attached loop device and the file backing it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attached {
    pub device: PathBuf,
    /// (major, minor) of the loop block device.
    pub dev: (u32, u32),
    pub backing_file: PathBuf,
}

#[cfg_attr(not(target_os = "android"), allow(dead_code))]
fn loop_number(name: &str) -> Option<u32> {
    name.strip_prefix("loop")?.parse().ok()
}

#[cfg_attr(not(target_os = "android"), allow(dead_code))]
fn parse_backing_file(text: &str) -> Option<PathBuf> {
    let path = text.trim_end();
    let path = path.strip_suffix(" (deleted)").unwrap_or(path).trim();
    (!path.is_empty()).then(|| PathBuf::from(path))
}

#[cfg(target_os = "android")]
pub use android::*;

#[cfg(target_os = "android")]
mod android {
    use super::Attached;
    use anyhow::{Context, Result};
    use std::fs::{self, File};
    use std::io::{self, ErrorKind};
    use std::os::fd::AsRawFd;
    use std::path::{Path, PathBuf};

    const CONTROL: &str = "/dev/loop-control";

    const CLR_FD: u32 = 0x4C01;
    const GET_FREE: u32 = 0x4C82;
    const CONFIGURE: u32 = 0x4C0A;

    /// The device only ever reads. It stays pointed at the file until the
    /// recovery ends, which is as long as anything mounted from it lasts.
    const READ_ONLY: u32 = 1;

    /// Every field is a plain number or a run of bytes, so the request is
    /// made by zeroing it and filling in what matters.
    #[repr(C)]
    struct Info {
        device: u64,
        inode: u64,
        rdevice: u64,
        offset: u64,
        size_limit: u64,
        number: u32,
        encrypt_type: u32,
        encrypt_key_size: u32,
        flags: u32,
        file_name: [u8; 64],
        crypt_name: [u8; 64],
        encrypt_key: [u8; 32],
        init: [u64; 2],
    }

    #[repr(C)]
    struct Config {
        fd: u32,
        block_size: u32,
        info: Info,
        reserved: [u64; 8],
    }

    /// Open `file` from `offset` for `length` bytes as a block device, and
    /// give its path. The device stays attached until [`detach`] lets it go.
    pub fn attach(file: &Path, offset: u64, length: u64) -> Result<PathBuf> {
        let backing = File::open(file).with_context(|| format!("open {}", file.display()))?;
        let control = File::open(CONTROL).with_context(|| format!("open {CONTROL}"))?;
        let number = unsafe { libc::ioctl(control.as_raw_fd(), GET_FREE as libc::Ioctl) };
        if number < 0 {
            return Err(std::io::Error::last_os_error()).context("ask for a free loop device");
        }
        let path = device_node(number as u32)?;
        let device = File::options()
            .read(true)
            .write(true)
            .open(&path)
            .with_context(|| format!("open {}", path.display()))?;
        let mut config: Config = unsafe { std::mem::zeroed() };
        config.fd = backing.as_raw_fd() as u32;
        config.info.offset = offset;
        config.info.size_limit = length;
        config.info.flags = READ_ONLY;
        if unsafe { libc::ioctl(device.as_raw_fd(), CONFIGURE as libc::Ioctl, &mut config) } < 0 {
            return Err(std::io::Error::last_os_error()).with_context(|| format!("point {} at {}", path.display(), file.display()));
        }
        Ok(path)
    }

    /// Currently attached loop devices and the files backing them.
    pub fn attached() -> Result<Vec<Attached>> {
        let mut found = Vec::new();
        for entry in fs::read_dir("/sys/block").context("read /sys/block")? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(number) = name.to_str().and_then(super::loop_number) else { continue };
            let backing_path = entry.path().join("loop/backing_file");
            let text = match fs::read_to_string(&backing_path) {
                Ok(s) => s,
                Err(e) if e.kind() == ErrorKind::NotFound => continue,
                Err(e) => return Err(e).with_context(|| format!("read {}", backing_path.display())),
            };
            let Some(backing_file) = super::parse_backing_file(&text) else { continue };
            let device = device_node(number)?;
            let dev = match crate::devnum(&device) {
                Ok(dev) => dev,
                Err(e) if e.downcast_ref::<io::Error>().is_some_and(|io| io.kind() == ErrorKind::NotFound) => continue,
                Err(e) => return Err(e),
            };
            found.push(Attached { device, dev, backing_file });
        }
        Ok(found)
    }

    /// Detach the loop device at `device`, or mark it autoclear if still open
    /// behind a detached mount.
    pub fn detach(device: &Path) -> Result<()> {
        let f = File::open(device).with_context(|| format!("open {}", device.display()))?;
        if unsafe { libc::ioctl(f.as_raw_fd(), CLR_FD as libc::Ioctl, 0 as libc::c_int) } < 0 {
            let e = io::Error::last_os_error();
            if e.raw_os_error() == Some(libc::ENXIO) {
                return Ok(());
            }
            return Err(e).with_context(|| format!("detach {}", device.display()));
        }
        Ok(())
    }

    /// Where the kernel put the loop device it made: Android keeps its
    /// block devices in their own directory.
    fn device_node(number: u32) -> Result<PathBuf> {
        for dir in ["/dev/block", "/dev"] {
            let path = Path::new(dir).join(format!("loop{number}"));
            if path.exists() {
                return Ok(path);
            }
        }
        anyhow::bail!("the kernel handed out loop device {number}, which is in neither /dev/block nor /dev")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_loop_block_names_and_backing_files() {
        assert_eq!(loop_number("loop0"), Some(0));
        assert_eq!(loop_number("loop12"), Some(12));
        assert_eq!(loop_number("dm-0"), None);
        assert_eq!(loop_number("loop0p1"), None);
        assert_eq!(loop_number("loop"), None);

        assert_eq!(
            parse_backing_file("/system_ext/apex/com.android.vndk.v34.apex\n"),
            Some(PathBuf::from("/system_ext/apex/com.android.vndk.v34.apex"))
        );
        assert_eq!(
            parse_backing_file("/system_ext/apex/com.android.vndk.v34.apex (deleted)\n"),
            Some(PathBuf::from("/system_ext/apex/com.android.vndk.v34.apex"))
        );
        assert_eq!(parse_backing_file(""), None);
        assert_eq!(parse_backing_file("  \n"), None);
        assert_eq!(parse_backing_file(" (deleted)\n"), None);
    }
}
