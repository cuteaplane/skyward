use abootimg_oxide::binrw::{io::Cursor, BinRead, BinWrite};
use abootimg_oxide::VendorHeader;
use anyhow::{anyhow, bail, ensure, Context, Result};
use std::fs;
use std::path::Path;

/// Magic bytes at the start of an Android vendor boot image header.
pub const MAGIC: &[u8] = b"VNDRBOOT";

/// Vendor ramdisk table entry type for the recovery ramdisk fragment.
pub const RAMDISK_TYPE_RECOVERY: u32 = 2;

/// Minimum byte length of a v4 vendor ramdisk table entry (`size`, `offset`, `type`, `name`).
const MIN_ENTRY_SIZE: usize = 44;

/// One fragment inside a version 4 vendor boot image's ramdisk table.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VendorRamdiskEntry {
    pub ramdisk_type: u32,
    pub name: String,
    pub data: Vec<u8>,
    raw_entry: Vec<u8>,
}

/// A vendor boot image with header version 4 (`vendor_boot`) split into its
/// header, ramdisk fragments, DTB, and optional bootconfig.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VendorBootImage {
    pub header: VendorHeader,
    pub ramdisks: Vec<VendorRamdiskEntry>,
    pub dtb: Vec<u8>,
    pub bootconfig: Vec<u8>,
}

fn section(bytes: &[u8], at: usize, len: u32, what: &str) -> Result<Vec<u8>> {
    let end = at.checked_add(len as usize).ok_or_else(|| anyhow!("{what} size overflows"))?;
    bytes.get(at..end).map(<[u8]>::to_vec).ok_or_else(|| anyhow!("{what} runs past the end of the image"))
}

fn pad(out: &mut Vec<u8>, page_size: usize) {
    out.resize(out.len().div_ceil(page_size) * page_size, 0);
}

/// Read the recovery ramdisk table metadata from `table` without decoding payloads.
/// Returns `(size, offset)` for the first entry whose type is [`RAMDISK_TYPE_RECOVERY`].
pub fn find_recovery_entry(table: &[u8], entry_num: u32, entry_size: u32) -> Result<Option<(u32, u32)>> {
    let es = entry_size as usize;
    ensure!(es >= MIN_ENTRY_SIZE, "vendor ramdisk table entry size {es} is smaller than {MIN_ENTRY_SIZE}");
    let total = (entry_num as usize).checked_mul(es).ok_or_else(|| anyhow!("vendor ramdisk table overflows"))?;
    ensure!(table.len() >= total, "vendor ramdisk table runs past the end of the image");
    for i in 0..entry_num as usize {
        let entry = &table[i * es..(i + 1) * es];
        let size = u32::from_le_bytes(entry[0..4].try_into().expect("4 bytes"));
        let offset = u32::from_le_bytes(entry[4..8].try_into().expect("4 bytes"));
        let rtype = u32::from_le_bytes(entry[8..12].try_into().expect("4 bytes"));
        if rtype == RAMDISK_TYPE_RECOVERY {
            return Ok(Some((size, offset)));
        }
    }
    Ok(None)
}

impl VendorBootImage {
    /// Whether `bytes` start with a vendor boot header.
    pub fn is_vendor_boot(bytes: &[u8]) -> bool {
        bytes.starts_with(MAGIC)
    }

    /// Read and parse a vendor boot image from `path`.
    pub fn read(path: &Path) -> Result<Self> {
        let bytes = fs::read(path).with_context(|| format!("read {}", path.display()))?;
        Self::parse(&bytes).with_context(|| format!("read {}", path.display()))
    }

    /// Parse a version 4 vendor boot image from raw bytes (which may include trailing partition padding/AVB).
    pub fn parse(bytes: &[u8]) -> Result<Self> {
        let header = VendorHeader::read(&mut Cursor::new(bytes)).context("vendor boot header")?;
        let v4 = header
            .v4
            .as_ref()
            .ok_or_else(|| anyhow!("vendor boot header version {} has no ramdisk table", header.header_version()))?;
        ensure!(header.page_size > 0, "vendor boot page_size is zero");

        let ramdisk_blob = section(bytes, header.ramdisk_position(), header.vendor_ramdisk_size, "vendor ramdisk")?;
        let dtb = section(bytes, header.dtb_position(), header.dtb_size, "dtb")?;
        let table = section(bytes, header.ramdisk_table_position(), v4.vendor_ramdisk_table_size, "vendor ramdisk table")?;
        let bootconfig_pos = header.bootconfig_position().context("missing v4 bootconfig position")?;
        let bootconfig = section(bytes, bootconfig_pos, v4.bootconfig_size, "bootconfig")?;

        let entry_size = v4.vendor_ramdisk_table_entry_size as usize;
        let entry_num = v4.vendor_ramdisk_table_entry_num as usize;
        ensure!(entry_size >= MIN_ENTRY_SIZE, "vendor ramdisk table entry size {entry_size} is smaller than {MIN_ENTRY_SIZE}");
        let needed = entry_num.checked_mul(entry_size).ok_or_else(|| anyhow!("vendor ramdisk table overflows"))?;
        ensure!(table.len() >= needed, "vendor ramdisk table smaller than {entry_num} entries");

        let mut ramdisks = Vec::with_capacity(entry_num);
        for i in 0..entry_num {
            let raw_entry = table[i * entry_size..(i + 1) * entry_size].to_vec();
            let size = u32::from_le_bytes(raw_entry[0..4].try_into().expect("4 bytes"));
            let offset = u32::from_le_bytes(raw_entry[4..8].try_into().expect("4 bytes"));
            let ramdisk_type = u32::from_le_bytes(raw_entry[8..12].try_into().expect("4 bytes"));
            let name_raw = &raw_entry[12..44];
            let name_end = name_raw.iter().position(|&b| b == 0).unwrap_or(name_raw.len());
            let name = String::from_utf8_lossy(&name_raw[..name_end]).into_owned();
            let data = section(&ramdisk_blob, offset as usize, size, "ramdisk fragment")?;
            ramdisks.push(VendorRamdiskEntry { ramdisk_type, name, data, raw_entry });
        }

        Ok(VendorBootImage { header, ramdisks, dtb, bootconfig })
    }

    /// Return the index of the recovery ramdisk fragment (`type == 2`), if present.
    pub fn recovery_index(&self) -> Option<usize> {
        self.ramdisks.iter().position(|e| e.ramdisk_type == RAMDISK_TYPE_RECOVERY)
    }

    /// Return the compressed bytes of the recovery ramdisk fragment.
    pub fn recovery_ramdisk(&self) -> Result<&[u8]> {
        let idx = self.recovery_index().context("vendor boot image contains no recovery ramdisk fragment")?;
        Ok(&self.ramdisks[idx].data)
    }

    /// Replace the bytes of the recovery ramdisk fragment.
    pub fn set_recovery_ramdisk(&mut self, data: Vec<u8>) -> Result<()> {
        let idx = self.recovery_index().context("vendor boot image contains no recovery ramdisk fragment")?;
        self.ramdisks[idx].data = data;
        Ok(())
    }

    /// Serialize the vendor boot image with updated section sizes and ramdisk table offsets.
    pub fn to_bytes(&self) -> Result<Vec<u8>> {
        let mut header = self.header.clone();
        let page_size = header.page_size as usize;
        ensure!(page_size > 0, "vendor boot page_size is zero");
        let Some(mut v4) = header.v4.clone() else {
            bail!("vendor boot header version {} has no ramdisk table", header.header_version());
        };
        let entry_size = v4.vendor_ramdisk_table_entry_size as usize;
        ensure!(entry_size >= MIN_ENTRY_SIZE, "vendor ramdisk table entry size {entry_size} is smaller than {MIN_ENTRY_SIZE}");

        let mut ramdisk_blob = Vec::new();
        let mut table = Vec::with_capacity(self.ramdisks.len() * entry_size);
        for entry in &self.ramdisks {
            ensure!(entry.raw_entry.len() == entry_size, "ramdisk table entry size mismatch");
            let offset = u32::try_from(ramdisk_blob.len()).context("vendor ramdisk offset")?;
            let size = u32::try_from(entry.data.len()).context("vendor ramdisk fragment size")?;
            ramdisk_blob.extend_from_slice(&entry.data);

            let mut raw = entry.raw_entry.clone();
            raw[0..4].copy_from_slice(&size.to_le_bytes());
            raw[4..8].copy_from_slice(&offset.to_le_bytes());
            table.extend_from_slice(&raw);
        }

        header.vendor_ramdisk_size = u32::try_from(ramdisk_blob.len()).context("vendor ramdisk size")?;
        header.dtb_size = u32::try_from(self.dtb.len()).context("dtb size")?;
        v4.vendor_ramdisk_table_size = u32::try_from(table.len()).context("ramdisk table size")?;
        v4.vendor_ramdisk_table_entry_num = u32::try_from(self.ramdisks.len()).context("ramdisk table count")?;
        v4.bootconfig_size = u32::try_from(self.bootconfig.len()).context("bootconfig size")?;
        header.v4 = Some(v4);

        let mut out = Vec::new();
        header.write(&mut Cursor::new(&mut out)).context("write vendor boot header")?;
        pad(&mut out, page_size);
        out.extend_from_slice(&ramdisk_blob);
        pad(&mut out, page_size);
        out.extend_from_slice(&self.dtb);
        pad(&mut out, page_size);
        out.extend_from_slice(&table);
        pad(&mut out, page_size);
        if !self.bootconfig.is_empty() {
            out.extend_from_slice(&self.bootconfig);
            pad(&mut out, page_size);
        }
        Ok(out)
    }

    /// Construct a `VendorHeaderV4` helper record (primarily for tests/builders).
    #[cfg(test)]
    pub(crate) fn synthetic(ramdisks: Vec<(u32, &str, Vec<u8>)>, dtb: Vec<u8>) -> Self {
        use abootimg_oxide::VendorHeaderV4;
        let entry_size = 108usize;
        let entries = ramdisks
            .into_iter()
            .map(|(ramdisk_type, name, data)| {
                let mut raw_entry = vec![0u8; entry_size];
                raw_entry[8..12].copy_from_slice(&ramdisk_type.to_le_bytes());
                let bytes = name.as_bytes();
                let copy_len = bytes.len().min(32);
                raw_entry[12..12 + copy_len].copy_from_slice(&bytes[..copy_len]);
                VendorRamdiskEntry { ramdisk_type, name: name.to_string(), data, raw_entry }
            })
            .collect::<Vec<_>>();
        let header = VendorHeader {
            page_size: 4096,
            kernel_addr: 0x4008_0000,
            ramdisk_addr: 0x4400_0000,
            vendor_ramdisk_size: 0,
            cmdline: Box::new([0u8; 2048]),
            tags_addr: 0x4000_0100,
            board_name: *b"opd2501\0\0\0\0\0\0\0\0\0",
            dtb_size: dtb.len() as u32,
            dtb_addr: 0x4800_0000,
            v4: Some(VendorHeaderV4 {
                vendor_ramdisk_table_size: (entries.len() * entry_size) as u32,
                vendor_ramdisk_table_entry_num: entries.len() as u32,
                vendor_ramdisk_table_entry_size: entry_size as u32,
                bootconfig_size: 0,
            }),
        };
        VendorBootImage { header, ramdisks: entries, dtb, bootconfig: Vec::new() }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vendor_boot_v4_round_trips_and_updates_recovery_fragment() {
        let plat = b"platform-ramdisk-payload".to_vec();
        let rec = b"stock-recovery-payload".to_vec();
        let dtb = b"fake-dtb-blob".to_vec();
        let img = VendorBootImage::synthetic(vec![(1, "", plat.clone()), (RAMDISK_TYPE_RECOVERY, "recovery", rec.clone())], dtb.clone());
        let bytes = img.to_bytes().unwrap();
        assert!(VendorBootImage::is_vendor_boot(&bytes));

        let mut parsed = VendorBootImage::parse(&bytes).unwrap();
        assert_eq!(parsed.to_bytes().unwrap(), bytes);
        assert_eq!(parsed.ramdisks.len(), 2);
        assert_eq!(parsed.ramdisks[0].data, plat);
        assert_eq!(parsed.recovery_ramdisk().unwrap(), rec.as_slice());
        assert_eq!(parsed.dtb, dtb);

        let new_rec = b"skyward-recovery-fragment-larger-payload".to_vec();
        parsed.set_recovery_ramdisk(new_rec.clone()).unwrap();
        let repacked = parsed.to_bytes().unwrap();
        let re_parsed = VendorBootImage::parse(&repacked).unwrap();
        assert_eq!(re_parsed.ramdisks[0].data, plat);
        assert_eq!(re_parsed.recovery_ramdisk().unwrap(), new_rec.as_slice());
        assert_eq!(re_parsed.dtb, dtb);
        assert_eq!(re_parsed.header.ramdisk_table_position(), re_parsed.header.dtb_position() + 4096);
    }

    #[test]
    fn find_recovery_entry_reads_table_entry() {
        let img = VendorBootImage::synthetic(vec![(1, "", vec![1, 2, 3]), (RAMDISK_TYPE_RECOVERY, "recovery", vec![4, 5, 6, 7])], Vec::new());
        let bytes = img.to_bytes().unwrap();
        let parsed = VendorBootImage::parse(&bytes).unwrap();
        let v4 = parsed.header.v4.as_ref().unwrap();
        let table = &bytes[parsed.header.ramdisk_table_position()..parsed.header.ramdisk_table_position() + v4.vendor_ramdisk_table_size as usize];
        assert_eq!(
            find_recovery_entry(table, v4.vendor_ramdisk_table_entry_num, v4.vendor_ramdisk_table_entry_size).unwrap(),
            Some((4, 3))
        );
    }
}
