//! Android boot images with header version 3 or 4, and the newc archives
//! their ramdisks are: read, changed and written again, by the image packer
//! on a computer and by the recovery on the phone.

pub mod avb;
mod image;
mod ramdisk;
mod vendor;

pub use image::BootImage;
pub use ramdisk::{lz4_legacy, Entry, Ramdisk};
pub use vendor::{find_recovery_entry, VendorBootImage, VendorRamdiskEntry, RAMDISK_TYPE_RECOVERY};
