//! Keeping this recovery in the recovery partitions an install writes
//! over: this recovery as its partition holds it, what each slot's
//! partition held before the install, and which slots get it back after.

use crate::image;
use anyhow::{Context, Result};
use sha2::{Digest, Sha256};
use skyward_bootimg::{avb, VendorBootImage};
use skyward_vab::Slot;
use std::fs::File;
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};

const PARTITION: &str = "recovery";
const VENDOR_BOOT: &str = "vendor_boot";

/// What a slot's recovery partition holds: a digest of all of it, and
/// whether that is Skyward, any build of it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Held {
    pub digest: [u8; 32],
    pub skyward: bool,
}

enum Target {
    Recovery { image: Vec<u8> },
    VendorBoot { recovery_ramdisk: Vec<u8> },
}

/// This recovery, held from the current slot's recovery partition before
/// an install, and what each slot's partition held then, slot A first.
pub struct Kept {
    dir: PathBuf,
    target: Target,
    own: [u8; 32],
    before: [Held; 2],
}

fn has_pair(dir: &Path, partition: &str) -> Result<bool> {
    let a = image::device(dir, partition, Slot::A)
        .try_exists()
        .with_context(|| format!("look for {partition}_a"))?;
    let b = image::device(dir, partition, Slot::B)
        .try_exists()
        .with_context(|| format!("look for {partition}_b"))?;
    Ok(a && b)
}

impl Kept {
    /// Hold this recovery from the recovery (or vendor_boot) partitions among
    /// the links in `dir`, before an install; none when the partition of the
    /// `current` slot does not hold Skyward, as when it was started without being
    /// flashed.
    pub fn hold(dir: &Path, current: Slot) -> Result<Option<Kept>> {
        if has_pair(dir, PARTITION)? {
            let (a, image_a) = read(&image::device(dir, PARTITION, Slot::A))?;
            let (b, image_b) = read(&image::device(dir, PARTITION, Slot::B))?;
            let (held, image) = match current {
                Slot::A => (a, image_a),
                Slot::B => (b, image_b),
            };
            return Ok(held.skyward.then(|| Kept {
                dir: dir.to_path_buf(),
                target: Target::Recovery { image },
                own: held.digest,
                before: [a, b],
            }));
        }
        if has_pair(dir, VENDOR_BOOT)? {
            let (a, frag_a) = read_vendor_boot(&image::device(dir, VENDOR_BOOT, Slot::A))?;
            let (b, frag_b) = read_vendor_boot(&image::device(dir, VENDOR_BOOT, Slot::B))?;
            let (held, frag) = match current {
                Slot::A => (a, frag_a),
                Slot::B => (b, frag_b),
            };
            return Ok(held
                .skyward
                .then(|| {
                    frag.map(|recovery_ramdisk| Kept {
                        dir: dir.to_path_buf(),
                        target: Target::VendorBoot { recovery_ramdisk },
                        own: held.digest,
                        before: [a, b],
                    })
                })
                .flatten());
        }
        // Surface the normal missing `recovery_a` error when neither exists.
        read(&image::device(dir, PARTITION, Slot::A))?;
        Ok(None)
    }

    /// The slots whose recovery partition gets this recovery back, by what
    /// the partitions hold once the install is done; `next` is the slot
    /// that starts next.
    pub fn wanted(&self, next: Slot) -> Result<Vec<Slot>> {
        let [a, b] = match &self.target {
            Target::Recovery { .. } => {
                [read(&image::device(&self.dir, PARTITION, Slot::A))?.0, read(&image::device(&self.dir, PARTITION, Slot::B))?.0]
            }
            Target::VendorBoot { .. } => [
                read_vendor_boot(&image::device(&self.dir, VENDOR_BOOT, Slot::A))?.0,
                read_vendor_boot(&image::device(&self.dir, VENDOR_BOOT, Slot::B))?.0,
            ],
        };
        Ok(restore(self.before, [a, b], self.own, next))
    }

    /// Write this recovery into the recovery (or vendor_boot recovery fragment)
    /// partitions of `slots` and read each back; `progress` hears the bytes so
    /// far, of all.
    pub fn write(&self, slots: &[Slot], progress: &mut dyn FnMut(u64, u64)) -> Result<()> {
        match &self.target {
            Target::Recovery { image } => {
                let devices: Vec<PathBuf> = slots.iter().map(|&slot| image::device(&self.dir, PARTITION, slot)).collect();
                image::flash(&mut Cursor::new(image), image.len() as u64, &devices, progress)
            }
            Target::VendorBoot { recovery_ramdisk } => {
                if slots.is_empty() {
                    return Ok(());
                }
                let mut prepared = Vec::with_capacity(slots.len());
                for &slot in slots {
                    let path = image::device(&self.dir, VENDOR_BOOT, slot);
                    let raw = read_bytes(&path)?;
                    let size = raw.len();
                    let mut img = VendorBootImage::parse(&raw).with_context(|| format!("parse {}", path.display()))?;
                    img.set_recovery_ramdisk(recovery_ramdisk.clone())
                        .with_context(|| format!("replace recovery ramdisk in {}", path.display()))?;
                    let rebuilt = img.to_bytes().with_context(|| format!("pack {}", path.display()))?;
                    let footed = avb::footed(&rebuilt, VENDOR_BOOT, size, &Sha256::digest(&rebuilt))
                        .with_context(|| format!("foot {}", path.display()))?;
                    prepared.push((path, footed));
                }
                let total_all: u64 = prepared.iter().map(|(_, b)| b.len() as u64 * 2).sum();
                let mut offset = 0u64;
                for (path, bytes) in prepared {
                    let len = bytes.len() as u64;
                    image::flash(&mut Cursor::new(&bytes), len, &[path], &mut |done, _| progress(offset + done, total_all))?;
                    offset += len * 2;
                }
                Ok(())
            }
        }
    }
}

fn read_bytes(path: &Path) -> Result<Vec<u8>> {
    let mut file = File::open(path).with_context(|| format!("open {}", path.display()))?;
    image::drop_cache(&file).with_context(|| format!("drop the cached pages of {}", path.display()))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).with_context(|| format!("read {}", path.display()))?;
    Ok(bytes)
}

/// What the partition at `path` holds, read past any pages cached of it,
/// and all of it.
fn read(path: &Path) -> Result<(Held, Vec<u8>)> {
    let bytes = read_bytes(path)?;
    let skyward = image::is_skyward(&mut Cursor::new(&bytes)).with_context(|| format!("look into {}", path.display()))?;
    Ok((Held { digest: Sha256::digest(&bytes).into(), skyward }, bytes))
}

/// What a vendor_boot partition holds, hashing its recovery ramdisk fragment
/// (when present) so updates to the platform ramdisk or DTB do not mask a
/// recovery change and vice versa.
fn read_vendor_boot(path: &Path) -> Result<(Held, Option<Vec<u8>>)> {
    let bytes = read_bytes(path)?;
    let skyward = image::is_skyward(&mut Cursor::new(&bytes)).with_context(|| format!("look into {}", path.display()))?;
    if let Ok(img) = VendorBootImage::parse(&bytes)
        && let Ok(frag) = img.recovery_ramdisk()
    {
        return Ok((Held { digest: Sha256::digest(frag).into(), skyward }, Some(frag.to_vec())));
    }
    Ok((Held { digest: Sha256::digest(&bytes).into(), skyward: false }, None))
}

/// The slots whose recovery partition gets this recovery back once an
/// install is done, by what each held `before` and `after` it, slot A
/// first: the slot that starts next, `next`, unless it holds this build,
/// whose digest is `own`; and any other the install wrote over with
/// something that is not Skyward.
pub fn restore(before: [Held; 2], after: [Held; 2], own: [u8; 32], next: Slot) -> Vec<Slot> {
    [Slot::A, Slot::B]
        .into_iter()
        .filter(|&slot| {
            let k = slot.number() as usize;
            match slot == next {
                true => after[k].digest != own,
                false => after[k].digest != before[k].digest && !after[k].skyward,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::image::samples::recovery;

    const SKYWARD: Held = Held { digest: [1; 32], skyward: true };
    const OWN: [u8; 32] = SKYWARD.digest;
    /// Another build of Skyward.
    const OTHER_BUILD: Held = Held { digest: [4; 32], skyward: true };
    const STOCK: Held = Held { digest: [2; 32], skyward: false };
    const OLD: Held = Held { digest: [3; 32], skyward: false };

    #[test]
    fn the_slot_that_starts_next_gets_this_build() {
        assert_eq!(restore([SKYWARD, OLD], [SKYWARD, STOCK], OWN, Slot::B), [Slot::B], "an update or a package that went to slot B");
        assert_eq!(restore([SKYWARD, OLD], [SKYWARD, OLD], OWN, Slot::B), [Slot::B], "an older recovery there, left alone by the install");
        assert_eq!(restore([SKYWARD, OTHER_BUILD], [SKYWARD, OTHER_BUILD], OWN, Slot::B), [Slot::B], "another build of Skyward there");
        assert!(restore([SKYWARD, SKYWARD], [SKYWARD, SKYWARD], OWN, Slot::A).is_empty(), "this recovery is there already");
    }

    #[test]
    fn elsewhere_it_goes_back_only_where_the_install_wrote_something_else() {
        assert!(restore([SKYWARD, OLD], [SKYWARD, OLD], OWN, Slot::A).is_empty(), "a package that left recovery alone, such as a root installer");
        assert_eq!(restore([SKYWARD, OLD], [SKYWARD, STOCK], OWN, Slot::A), [Slot::B]);
        assert_eq!(restore([SKYWARD, OLD], [STOCK, STOCK], OWN, Slot::A), [Slot::A, Slot::B]);
        assert!(restore([SKYWARD, OLD], [SKYWARD, OTHER_BUILD], OWN, Slot::A).is_empty(), "a package that put another build of Skyward in");
    }

    /// Recovery partitions of `size` bytes holding `a` and `b`.
    fn partitions(a: &[u8], b: &[u8], size: usize) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for (name, image) in [("recovery_a", a), ("recovery_b", b)] {
            let mut bytes = image.to_vec();
            bytes.resize(size, 0);
            std::fs::write(dir.path().join(name), bytes).unwrap();
        }
        dir
    }

    #[test]
    fn this_recovery_goes_back_where_an_install_wrote_over_it() {
        let (skyward, stock) = (recovery(true), recovery(false));
        let size = skyward.len().max(stock.len()) + 4096;
        let dir = partitions(&skyward, &stock, size);
        let kept = Kept::hold(dir.path(), Slot::A).unwrap().expect("slot A's partition holds Skyward");
        assert!(kept.wanted(Slot::A).unwrap().is_empty(), "nothing written over");
        // A package puts the stock recovery in both slots.
        let mut written = stock.clone();
        written.resize(size, 0);
        std::fs::write(dir.path().join("recovery_a"), &written).unwrap();
        assert_eq!(kept.wanted(Slot::A).unwrap(), [Slot::A], "slot B held the stock recovery already");
        let mut told = Vec::new();
        kept.write(&[Slot::A], &mut |done, total| told.push((done, total))).unwrap();
        assert_eq!(told.last(), Some(&(2 * size as u64, 2 * size as u64)), "written and read back");
        let mut whole = skyward.clone();
        whole.resize(size, 0);
        assert_eq!(std::fs::read(dir.path().join("recovery_a")).unwrap(), whole);
        assert!(kept.wanted(Slot::A).unwrap().is_empty());
        assert_eq!(kept.wanted(Slot::B).unwrap(), [Slot::B], "an install that has slot B start next");
    }

    #[test]
    fn nothing_is_kept_when_this_recovery_was_started_without_being_flashed() {
        let dir = partitions(&recovery(false), &recovery(false), 1 << 20);
        assert!(Kept::hold(dir.path(), Slot::B).unwrap().is_none());
        let erased = partitions(&recovery(true), &[], 1 << 20);
        assert!(Kept::hold(erased.path(), Slot::B).unwrap().is_none(), "an erased partition");
        assert!(Kept::hold(erased.path(), Slot::A).unwrap().is_some());
    }

    #[test]
    fn vendor_boot_recovery_fragment_is_transplanted_onto_new_ota_vendor_boot() {
        use crate::image::samples::{skyward_for, vendor_boot_with};
        use skyward_bootimg::BootImage;

        let skyward_frag = BootImage::parse(&skyward_for("opd2501")).unwrap().ramdisk;
        let stock_frag = BootImage::parse(&recovery(false)).unwrap().ramdisk;
        let old_vboot = vendor_boot_with(b"old-platform", &skyward_frag, b"old-dtb");
        let old_stock = vendor_boot_with(b"old-platform", &stock_frag, b"old-dtb");

        let size = 128 * 1024;
        let dir = tempfile::tempdir().unwrap();
        for (name, bytes) in [("vendor_boot_a", &old_vboot), ("vendor_boot_b", &old_stock)] {
            let mut full = bytes.clone();
            full.resize(size, 0);
            std::fs::write(dir.path().join(name), full).unwrap();
        }

        let kept = Kept::hold(dir.path(), Slot::A).unwrap().expect("slot A holds Skyward in vendor_boot");
        assert!(kept.wanted(Slot::A).unwrap().is_empty());

        // Simulate OTA writing new platform ramdisk + new dtb + stock recovery to vendor_boot_b.
        let mut ota_b = vendor_boot_with(b"new-ota-platform", &stock_frag, b"new-ota-dtb");
        ota_b.resize(size, 0);
        std::fs::write(dir.path().join("vendor_boot_b"), ota_b).unwrap();

        assert_eq!(kept.wanted(Slot::B).unwrap(), [Slot::B]);
        let mut told = Vec::new();
        kept.write(&[Slot::B], &mut |done, total| told.push((done, total))).unwrap();
        assert_eq!(told.last(), Some(&(2 * size as u64, 2 * size as u64)));

        let updated_b = std::fs::read(dir.path().join("vendor_boot_b")).unwrap();
        assert_eq!(updated_b.len(), size);
        assert_eq!(&updated_b[size - 64..size - 60], b"AVBf");
        let parsed_b = VendorBootImage::parse(&updated_b).unwrap();
        assert_eq!(parsed_b.ramdisks[0].data, b"new-ota-platform");
        assert_eq!(parsed_b.dtb, b"new-ota-dtb");
        assert_eq!(parsed_b.recovery_ramdisk().unwrap(), skyward_frag.as_slice());
        assert!(kept.wanted(Slot::B).unwrap().is_empty());
    }
}
