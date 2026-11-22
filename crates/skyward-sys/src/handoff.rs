//! The one-time flag in misc that asks the first program of init_boot to
//! bring the recovery up in a boot the bootloader started as a normal one.
//!
//! A phone whose bootloader skips the wireless chip's memory setup when it
//! starts the recovery cannot bring its WLAN up there. Restarting it as a
//! normal boot has the bootloader set the chip up, but then the system
//! starts instead of the recovery. The flag tells the first program of
//! init_boot, which runs before either, that this normal boot is meant to
//! end in the recovery: it clears the flag before doing anything else, so a
//! restart on the way falls back to the system, and unpacks the recovery
//! ramdisk over its own.
//!
//! The flag lives in misc, which the bootloader, Android and the recovery
//! share. Its magic and checksum keep random leftovers from being taken for
//! it, and it is only written over bytes that are all zero.

use anyhow::{bail, ensure, Context, Result};
use std::fs::{File, OpenOptions};
use std::io::{Seek, SeekFrom};
use std::os::unix::fs::FileExt;
use std::path::Path;

/// The flag's length, and the bytes it takes in misc.
pub const LEN: usize = 64;

/// What every flag opens with, sixteen bytes with the NUL.
pub const MAGIC: [u8; 16] = *b"SKYWARD_WLAN_V1\0";

/// The layout version of the bytes after the magic.
pub const VERSION: u32 = 1;

/// The flag that asks for the recovery with the wireless chip set up.
pub const ENABLE_WLAN: u32 = 1;

/// Where the flag is looked for, the largest first: 64 KiB, clear of the
/// bootloader message, the wipe package and the memory tagging message
/// Android keeps in misc; then 4 KiB, just after the bootloader message,
/// for a misc partition too small for the first.
const OFFSETS: [u64; 2] = [64 * 1024, 4 * 1024];

/// The bootloader message at the start of misc, which a flag never
/// overwrites.
const BCB: u64 = 2048;

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &b in bytes {
        crc ^= u32::from(b);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xedb8_8320 & 0u32.wrapping_sub(crc & 1));
        }
    }
    !crc
}

/// The flag `flags` asks for, laid out as it is in misc.
pub fn flag(flags: u32) -> [u8; LEN] {
    let mut raw = [0u8; LEN];
    raw[..MAGIC.len()].copy_from_slice(&MAGIC);
    raw[16..20].copy_from_slice(&VERSION.to_le_bytes());
    raw[20..24].copy_from_slice(&flags.to_le_bytes());
    let sum = crc32(&raw[..24]);
    raw[24..28].copy_from_slice(&sum.to_le_bytes());
    raw
}

/// What the bytes at a flag's place ask for, if they are a flag this
/// version knows.
fn read_flag(raw: &[u8; LEN]) -> Option<u32> {
    if raw[..MAGIC.len()] != MAGIC {
        return None;
    }
    let version = u32::from_le_bytes(raw[16..20].try_into().expect("4 bytes"));
    let flags = u32::from_le_bytes(raw[20..24].try_into().expect("4 bytes"));
    let sum = u32::from_le_bytes(raw[24..28].try_into().expect("4 bytes"));
    if version != VERSION || sum != crc32(&raw[..24]) || raw[28..].iter().any(|&b| b != 0) {
        return None;
    }
    Some(flags)
}

/// The partition's size in bytes. A block device's inode says nothing of
/// its size, so it is asked for from the end, which a regular file answers
/// with its length as well.
fn size(file: &mut File) -> Result<u64> {
    file.seek(SeekFrom::End(0)).context("seek to the end to find the partition's size")
}

fn read_at(file: &std::fs::File, at: u64) -> Result<[u8; LEN]> {
    let mut raw = [0u8; LEN];
    file.read_exact_at(&mut raw, at).with_context(|| format!("read the handoff flag at {at}"))?;
    Ok(raw)
}

/// The places in `file` the flag may take: those in [`OFFSETS`] that fit
/// in the file and are clear of the bootloader message.
fn places(len: u64) -> impl Iterator<Item = u64> {
    OFFSETS.into_iter().filter(move |&at| at >= BCB && at + LEN as u64 <= len)
}

/// How a misc partition stands for the handoff: its size, the place a flag
/// already sits at, and the first place still all zero that a flag could go
/// to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Standing {
    pub len: u64,
    pub flag: Option<u64>,
    pub clear: Option<u64>,
}

/// Read how `misc` stands for the handoff, without changing anything.
pub fn standing(misc: &Path) -> Result<Standing> {
    let mut file = OpenOptions::new().read(true).open(misc).with_context(|| format!("open {}", misc.display()))?;
    let len = size(&mut file)?;
    let (mut flag, mut clear) = (None, None);
    for at in places(len) {
        let raw = read_at(&file, at)?;
        if flag.is_none() && read_flag(&raw).is_some() {
            flag = Some(at);
        }
        if clear.is_none() && raw.iter().all(|&b| b == 0) {
            clear = Some(at);
        }
    }
    Ok(Standing { len, flag, clear })
}

/// Write the one-time flag that asks the next normal boot to bring the
/// recovery up with the wireless chip set up. It goes at the first place
/// still all zero; where none is, the write fails rather than overwrite
/// what misc holds.
pub fn write(misc: &Path) -> Result<()> {
    let mut file = OpenOptions::new().read(true).write(true).open(misc).with_context(|| format!("open {}", misc.display()))?;
    let len = size(&mut file)?;
    let raw = flag(ENABLE_WLAN);
    let mut room = false;
    for at in places(len) {
        room = true;
        let there = read_at(&file, at)?;
        // A flag an earlier try left is ours to replace; anything else is
        // not.
        if there.iter().all(|&b| b == 0) || read_flag(&there).is_some() {
            file.write_all_at(&raw, at).with_context(|| format!("write the handoff flag to {} at {at}", misc.display()))?;
            file.sync_all().with_context(|| format!("sync {}", misc.display()))?;
            return Ok(());
        }
    }
    ensure!(room, "{} is too small to hold the handoff flag ({len} bytes)", misc.display());
    let at = places(len).next().expect("a place was found above");
    bail!("{} holds no clear {} bytes at {at} for the handoff flag", misc.display(), LEN)
}

/// Take the flag, if it is there: clear it and sync before returning, so
/// that a restart on the way cannot find it again. `Ok(false)` means no
/// flag was there.
pub fn take(misc: &Path) -> Result<bool> {
    let mut file = OpenOptions::new().read(true).write(true).open(misc).with_context(|| format!("open {}", misc.display()))?;
    let len = size(&mut file)?;
    for at in places(len) {
        let raw = read_at(&file, at)?;
        let Some(flags) = read_flag(&raw) else { continue };
        file.write_all_at(&[0u8; LEN], at).with_context(|| format!("clear the handoff flag in {} at {at}", misc.display()))?;
        file.sync_all().with_context(|| format!("sync {}", misc.display()))?;
        ensure!(flags & ENABLE_WLAN != 0, "the handoff flag asks for nothing this recovery knows");
        return Ok(true);
    }
    Ok(false)
}

/// Clear every flag this version left, whether or not it is taken: the
/// way back for a phone whose boot went on to the system.
pub fn clear(misc: &Path) -> Result<()> {
    let mut file = OpenOptions::new().read(true).write(true).open(misc).with_context(|| format!("open {}", misc.display()))?;
    let len = size(&mut file)?;
    for at in places(len) {
        if read_flag(&read_at(&file, at)?).is_some() {
            file.write_all_at(&[0u8; LEN], at).with_context(|| format!("clear the handoff flag in {} at {at}", misc.display()))?;
        }
    }
    file.sync_all().with_context(|| format!("sync {}", misc.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    const MISC: u64 = 1 << 20;

    fn misc() -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("misc");
        // What a bootloader writes, and what Android keeps past it.
        let mut raw = vec![0u8; MISC as usize];
        raw[..13].copy_from_slice(b"boot-recovery");
        raw[16 * 1024] = 1;
        raw[32 * 1024 + 64..32 * 1024 + 128].fill(0x5a);
        fs::write(&path, &raw).unwrap();
        (dir, path)
    }

    #[test]
    fn the_size_is_asked_for_from_the_end() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("misc");
        fs::write(&path, vec![0u8; 4097]).unwrap();
        let mut file = File::open(&path).unwrap();
        assert_eq!(size(&mut file).unwrap(), 4097);
    }

    #[test]
    fn a_flag_is_written_taken_and_cleared() {
        let (_dir, path) = misc();
        let before = fs::read(&path).unwrap();
        write(&path).unwrap();
        let after = fs::read(&path).unwrap();
        // Everything but the flag at 64 KiB is as it was.
        let at = OFFSETS[0] as usize;
        assert_eq!(&after[..at], &before[..at]);
        assert_eq!(&after[at + LEN..], &before[at + LEN..]);
        assert_eq!(read_flag(after[at..at + LEN].try_into().unwrap()), Some(ENABLE_WLAN));

        assert!(take(&path).unwrap());
        assert_eq!(&fs::read(&path).unwrap()[at..at + LEN], &[0u8; LEN]);
        assert!(!take(&path).unwrap(), "a flag is taken once");
    }

    #[test]
    fn a_flag_that_is_not_one_is_left_alone() {
        let (_dir, path) = misc();
        let mut raw = fs::read(&path).unwrap();
        for at in OFFSETS {
            let at = at as usize;
            raw[at..at + LEN].fill(0x41);
        }
        fs::write(&path, &raw).unwrap();
        assert!(!take(&path).unwrap());
        assert!(write(&path).is_err(), "a place that is not clear is not written over");
        for at in OFFSETS {
            let at = at as usize;
            assert_eq!(&fs::read(&path).unwrap()[at..at + LEN], &[0x41; LEN]);
        }
    }

    #[test]
    fn a_damaged_flag_is_not_taken() {
        let (_dir, path) = misc();
        write(&path).unwrap();
        let mut raw = fs::read(&path).unwrap();
        let at = OFFSETS[0] as usize;
        raw[at + 20] ^= 0x80;
        fs::write(&path, &raw).unwrap();
        assert!(!take(&path).unwrap());
        assert_eq!(fs::read(&path).unwrap()[at + 20], raw[at + 20], "what was there is left as it was");
    }

    #[test]
    fn a_small_misc_takes_the_flag_after_the_bootloader_message() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("misc");
        fs::write(&path, vec![0u8; 8 * 1024]).unwrap();
        write(&path).unwrap();
        assert_eq!(read_flag(fs::read(&path).unwrap()[OFFSETS[1] as usize..][..LEN].try_into().unwrap()), Some(ENABLE_WLAN));
        assert!(take(&path).unwrap());
    }

    #[test]
    fn standing_says_where_the_flag_is_and_where_it_could_go() {
        let (_dir, path) = misc();
        let s = standing(&path).unwrap();
        assert_eq!((s.len, s.flag, s.clear), (MISC, None, Some(OFFSETS[0])));
        write(&path).unwrap();
        let s = standing(&path).unwrap();
        assert_eq!((s.flag, s.clear), (Some(OFFSETS[0]), Some(OFFSETS[1])));
    }

    #[test]
    fn a_misc_too_small_for_the_flag_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("misc");
        fs::write(&path, vec![0u8; 1024]).unwrap();
        assert!(write(&path).is_err());
        assert!(!take(&path).unwrap());
    }
}