use anyhow::{ensure, Context, Result};
use clap::{Parser, Subcommand};
use sha2::{Digest, Sha256};
use skyward_config::ramdisk as paths;
use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

mod described;

use skyward_bootimg::{avb, BootImage, Ramdisk, VendorBootImage};

/// Builds Skyward recovery images from a device's own stock images.
#[derive(Parser)]
#[command(name = "skyward-pack")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Print an image's header and the files in its ramdisk.
    List { image: PathBuf },
    /// Write one ramdisk file to stdout.
    Cat { image: PathBuf, path: String },
    /// Unpack and pack an image's ramdisk unchanged, to check that a rebuilt
    /// archive keeps every entry.
    Repack { image: PathBuf, out: PathBuf },
    /// Join a kernel and another image's ramdisk into one boot image.
    Boot {
        /// Image holding the kernel (the device's boot partition).
        #[arg(long)]
        kernel: PathBuf,
        /// Image holding the ramdisk.
        #[arg(long)]
        ramdisk: PathBuf,
        #[arg(long)]
        out: PathBuf,
    },
    /// Build a Skyward recovery image on top of the device's stock recovery:
    /// its init, adbd, SELinux policy and libraries stay, the recovery
    /// service becomes Skyward. The image fills the whole partition and ends
    /// in an unsigned AVB footer of its own.
    Recovery {
        /// The device's stock recovery image: the whole partition, as the
        /// phone or a full update package holds it, ending in its AVB footer.
        #[arg(long)]
        stock: PathBuf,
        /// Skyward built for the device (aarch64-linux-android).
        #[arg(long)]
        binary: PathBuf,
        /// The first program of a system installed beside the installed
        /// one, skyward-system-init built for the device and linked
        /// statically.
        #[arg(long)]
        system_init: PathBuf,
        /// The device configuration, devices/<codename>.toml.
        #[arg(long)]
        config: PathBuf,
        /// The UI typeface.
        #[arg(long)]
        font: PathBuf,
        /// The terminal's monospaced typeface.
        #[arg(long)]
        mono: PathBuf,
        /// The monospaced typeface's licence, which goes with it.
        #[arg(long)]
        mono_license: PathBuf,
        /// Optional maximum total vendor ramdisk size in bytes (for bootloaders
        /// with a fixed `mb_ramdisk` reservation).
        #[arg(long)]
        max_ramdisk_size: Option<usize>,
        #[arg(long)]
        out: PathBuf,
    },
    /// Put a handoff program in front of a stock init_boot image's first
    /// program: the original `init` becomes `init.next`, and the handoff
    /// program becomes `init`, so it can read misc and either bring the
    /// recovery up or become the original. The image fills the whole
    /// partition and ends in an unsigned AVB footer of its own.
    InitBoot {
        /// The phone's stock init_boot image: the whole partition, as the
        /// phone or a full update package holds it, ending in its AVB footer.
        #[arg(long)]
        stock: PathBuf,
        /// The handoff program, skyward-handoff-init built for the device and
        /// linked statically.
        #[arg(long)]
        handoff: PathBuf,
        #[arg(long)]
        out: PathBuf,
    },
    /// Print the stock build a device's recovery is made on, as lines of
    /// name=value: its version, where its full update package is, and the
    /// SHA-256 of the recovery partition in that package. Given somewhere
    /// to write it, also take that partition out of the package on its
    /// server, reading only what the partition takes, and write it there
    /// once its SHA-256 is that one.
    Stock {
        /// The device configuration, devices/<codename>.toml.
        #[arg(long)]
        config: PathBuf,
        /// Where to write the stock recovery image.
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// Take what a device's own partitions say of the programs they carry
    /// out of its stock build's full update package on its server: the
    /// init scripts, the service descriptions, the accounts and the build
    /// properties of each partition that carries such programs, written
    /// under `out` as the partition and then the path in it. Only the
    /// parts of the package that hold these files are downloaded, each
    /// checked against the package's own sum of it.
    Described {
        /// The device configuration, devices/<codename>.toml.
        #[arg(long)]
        config: PathBuf,
        /// A partition to take them out of; vendor, odm and system_ext
        /// when none is named.
        #[arg(long = "partition")]
        partitions: Vec<String>,
        /// The folder to write the files under, which is not there yet.
        #[arg(long)]
        out: PathBuf,
    },
}

fn main() -> Result<()> {
    match Cli::parse().cmd {
        Cmd::List { image } => list(&image),
        Cmd::Cat { image, path } => {
            let raw = std::fs::read(&image).with_context(|| format!("read {}", image.display()))?;
            let compressed = if VendorBootImage::is_vendor_boot(&raw) {
                VendorBootImage::parse(&raw)?.recovery_ramdisk()?.to_vec()
            } else {
                BootImage::parse(&raw)?.ramdisk
            };
            let rd = Ramdisk::decode(&compressed)?;
            let e = rd.find(&path).with_context(|| format!("{path} is not in the ramdisk"))?;
            std::io::stdout().write_all(&e.data)?;
            Ok(())
        }
        Cmd::Repack { image, out } => {
            let raw = std::fs::read(&image).with_context(|| format!("read {}", image.display()))?;
            if VendorBootImage::is_vendor_boot(&raw) {
                let mut img = VendorBootImage::parse(&raw)?;
                let encoded = Ramdisk::decode(img.recovery_ramdisk()?)?.encode()?;
                img.set_recovery_ramdisk(encoded)?;
                return write_vendor(&out, &img, &img.to_bytes()?);
            }
            let mut img = BootImage::parse(&raw)?;
            img.ramdisk = Ramdisk::decode(&img.ramdisk)?.encode()?;
            write(&out, &img, &img.to_bytes()?)
        }
        Cmd::Boot { kernel, ramdisk, out } => {
            let mut img = BootImage::read(&ramdisk)?;
            img.kernel = BootImage::read(&kernel)?.kernel;
            write(&out, &img, &img.to_bytes()?)
        }
        Cmd::Recovery { stock, binary, system_init, config, font, mono, mono_license, max_ramdisk_size, out } => {
            let size = partition_size(&stock)?;
            let stock_bytes = std::fs::read(&stock).with_context(|| format!("read {}", stock.display()))?;
            let assets = RecoveryAssets {
                binary: &binary,
                system_init: &system_init,
                config: &config,
                font: &font,
                mono: &mono,
                mono_license: &mono_license,
            };
            if VendorBootImage::is_vendor_boot(&stock_bytes) {
                let mut img = VendorBootImage::parse(&stock_bytes)?;
                let mut rd = Ramdisk::decode(img.recovery_ramdisk()?)?;
                patch_ramdisk(&mut rd, &stock, &assets)?;
                let footed = pack_vendor_recovery(&mut img, &mut rd, size, max_ramdisk_size)?;
                return write_vendor(&out, &img, &footed);
            }
            let mut img = BootImage::parse(&stock_bytes)?;
            let mut rd = Ramdisk::decode(&img.ramdisk)?;
            patch_ramdisk(&mut rd, &stock, &assets)?;
            img.ramdisk = rd.encode()?;
            let bytes = img.to_bytes()?;
            write(&out, &img, &avb::footed(&bytes, "recovery", size, &Sha256::digest(&bytes))?)
        }
        Cmd::InitBoot { stock, handoff, out } => {
            let size = partition_size(&stock)?;
            let raw = std::fs::read(&stock).with_context(|| format!("read {}", stock.display()))?;
            let mut img = BootImage::parse(&raw).with_context(|| format!("read {}", stock.display()))?;
            ensure!(img.kernel.is_empty(), "{} holds a kernel, so it is not an init_boot image", stock.display());
            let handoff = std::fs::read(&handoff).with_context(|| format!("read {}", handoff.display()))?;
            let mut rd = Ramdisk::decode(&img.ramdisk).with_context(|| format!("read the ramdisk in {}", stock.display()))?;
            handoff_in_front(&mut rd, &handoff, &stock)?;
            img.ramdisk = rd.encode().context("pack the init_boot ramdisk")?;
            let bytes = img.to_bytes()?;
            write(&out, &img, &avb::footed(&bytes, "init_boot", size, &Sha256::digest(&bytes))?)
        }
        Cmd::Stock { config, out } => {
            let stock = skyward_config::DeviceConfig::load(&config)?.stock.with_context(|| format!("{} names no stock build", config.display()))?;
            println!("version={}\npackage={}\nrecovery={}", stock.version, stock.package, stock.recovery);
            match out {
                Some(out) => take_stock_recovery(&stock, &out),
                None => Ok(()),
            }
        }
        Cmd::Described { config, partitions, out } => {
            let stock = skyward_config::DeviceConfig::load(&config)?.stock.with_context(|| format!("{} names no stock build", config.display()))?;
            let partitions = if partitions.is_empty() { skyward_programs::phone::PARTITIONS.map(str::to_string).to_vec() } else { partitions };
            described::take(&stock.package, &partitions, &out)
        }
    }
}

/// The partition a recovery is made on, as a full update package names it.
const RECOVERY: &str = "recovery";

/// The ramdisk file the first program of an init_boot image is, and the
/// name the one already there takes when a handoff program goes in front.
const INIT: &str = "init";
const INIT_NEXT: &str = "init.next";

/// Put the handoff program in front of the ramdisk's original first
/// program: the original takes the name `init.next`, and the handoff
/// program becomes `init`. A ramdisk that already has one is refused.
fn handoff_in_front(rd: &mut Ramdisk, handoff: &[u8], stock: &Path) -> Result<()> {
    ensure!(handoff.starts_with(b"\x7fELF"), "the handoff program is not an ELF file");
    ensure!(rd.find(INIT_NEXT).is_none(), "{} already has a handoff program in front of init", stock.display());
    let init = rd.entries.iter_mut().find(|e| e.name == INIT).with_context(|| format!("{} holds no {INIT}", stock.display()))?;
    ensure!(init.mode & 0o170000 == 0o100000, "{}'s {INIT} is not a regular file", stock.display());
    init.name = INIT_NEXT.to_string();
    rd.add(INIT, 0o755, handoff.to_vec())?;
    Ok(())
}

/// Take the recovery partition out of the stock build's full update package
/// on its server, reading only what that partition takes of it, and write it
/// to `out` once its SHA-256 is the one the configuration names.
fn take_stock_recovery(stock: &skyward_config::Stock, out: &Path) -> Result<()> {
    let parent = out.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    std::fs::create_dir_all(parent).with_context(|| format!("make {}", parent.display()))?;
    // Taken out beside where it goes, so it is moved there whole.
    let work = tempfile::Builder::new().prefix(".stock").tempdir_in(parent).with_context(|| format!("make a folder in {}", parent.display()))?;
    let payload = unpayload::Payload::open_url(&stock.package).with_context(|| format!("open {}", stock.package))?;
    let options = unpayload::ExtractOptions { output_dir: work.path().to_path_buf(), partitions: vec![RECOVERY.into()], ..Default::default() };
    let report = |event: unpayload::Event<'_>| match event {
        unpayload::Event::Started { partitions } => {
            for (name, bytes) in partitions {
                println!("taking {name} out of the package: {bytes} bytes");
            }
        }
        unpayload::Event::Extracted(image) => println!("took {} out: {} bytes", image.partition, image.size),
        unpayload::Event::Progress { .. } => {}
    };
    let taken = payload.extract(&options, &report).with_context(|| format!("take {RECOVERY} out of {}", stock.package))?;
    let image = taken.iter().find(|i| i.partition == RECOVERY).with_context(|| format!("{} holds no {RECOVERY} partition", stock.package))?;
    let sum = hex::encode(image.sha256.as_deref().context("the package's own sum of the image was not checked")?);
    ensure!(sum == stock.recovery, "the {RECOVERY} partition in {} has the SHA-256 {sum}, where the configuration names {}", stock.package, stock.recovery);
    std::fs::rename(&image.path, out).with_context(|| format!("move {} to {}", image.path.display(), out.display()))?;
    println!("wrote {} ({} bytes), its SHA-256 the one the configuration names", out.display(), image.size);
    Ok(())
}

/// The size of the partition `stock` fills: all of it, as the phone and a
/// full update package hold it, which its AVB footer ends.
fn partition_size(stock: &Path) -> Result<usize> {
    let mut file = File::open(stock).with_context(|| format!("open {}", stock.display()))?;
    let size = file.metadata().with_context(|| format!("stat {}", stock.display()))?.len();
    let mut magic = [0u8; 4];
    if size >= 64 {
        file.seek(SeekFrom::Start(size - 64)).with_context(|| format!("seek in {}", stock.display()))?;
        file.read_exact(&mut magic).with_context(|| format!("read {}", stock.display()))?;
    }
    ensure!(
        &magic == b"AVBf",
        "{} does not end in an AVB footer; give the whole recovery partition, as the phone or a full update package holds it",
        stock.display()
    );
    Ok(usize::try_from(size)?)
}

/// What a recovery image says about the build it is: the version and patch
/// levels of its own ramdisk's system and vendor partition, which are older
/// than those installed beside it whenever the phone has taken an update.
/// The phone's secure services read these to tell the secure world which
/// build is running, and keys the installed system made are refused when
/// they say the wrong one, so they are left out here for the recovery to
/// fill in from the installed system once it has that mounted.
#[cfg(test)]
const BUILD_VERSION: [&str; 3] = ["ro.build.version.release", "ro.build.version.security_patch", "ro.vendor.build.security_patch"];

/// Properties overridden or adopted dynamically by recovery, stripped across
/// every recovery prop file so Android init's first-write-wins `ro.*` loading
/// does not lock the stock values before our lines or `adopt_installed_version`.
const OVERRIDDEN_PROPS: [&str; 7] = [
    "ro.build.version.release",
    "ro.build.version.security_patch",
    "ro.vendor.build.security_patch",
    "ro.secure",
    "ro.adb.secure",
    "ro.debuggable",
    "ro.ota.allow_downgrade",
];

/// The scheduling profiles a recovery's programs look up by name. A
/// recovery's cgroup setup mounts no controllers, so of all a system's
/// profiles do, only the timer slack applies here.
const TASK_PROFILES: &[u8] = include_bytes!("task_profiles.json");

/// The init rules that give the USB port file transfer beside adb, which a
/// stock recovery does not offer.
const MTP_RC: &[u8] = include_bytes!("mtp.rc");

/// A property file without the lines that set any of `names`.
fn without(props: &[u8], names: &[&str]) -> Vec<u8> {
    let mut out = Vec::with_capacity(props.len());
    for line in props.split_inclusive(|b| *b == b'\n') {
        let key = line.split(|b| *b == b'=').next().unwrap_or_default();
        if !names.iter().any(|n| n.as_bytes() == key) {
            out.extend_from_slice(line);
        }
    }
    out
}

struct RecoveryAssets<'a> {
    binary: &'a Path,
    system_init: &'a Path,
    config: &'a Path,
    font: &'a Path,
    mono: &'a Path,
    mono_license: &'a Path,
}

fn patch_ramdisk(rd: &mut Ramdisk, stock: &Path, assets: &RecoveryAssets<'_>) -> Result<()> {
    // A stock recovery ramdisk has no third-party tree; refuse to build
    // on top of another custom recovery.
    if let Some(e) = rd.entries.iter().find(|e| e.name == "FFiles" || e.name.starts_with("twres")) {
        anyhow::bail!("{} holds {}, which is not a stock recovery", stock.display(), e.name);
    }
    let read = |p: &Path| std::fs::read(p).with_context(|| format!("read {}", p.display()));
    skyward_config::DeviceConfig::load(assets.config)?;
    rd.replace(paths::RECOVERY, read(assets.binary)?)?;
    // Install scripts look for the commands a stock recovery lacks
    // among its programs, and its unzip there too, a link to ziptool
    // until it points here; the recovery binary is each of them.
    let (_, recovery) = paths::RECOVERY.rsplit_once('/').expect("the recovery binary is in a folder");
    for command in paths::COMMANDS {
        rd.link(command, recovery)?;
    }
    rd.add(paths::SYSTEM_INIT, 0o755, read(assets.system_init)?)?;
    rd.add(paths::CONFIG, 0o644, read(assets.config)?)?;
    rd.add(paths::FONT, 0o644, read(assets.font)?)?;
    rd.add(paths::MONO, 0o644, read(assets.mono)?)?;
    rd.add(paths::MONO_LICENSE, 0o644, read(assets.mono_license)?)?;
    // A stock ramdisk may run logd without any scheduling profiles,
    // and logd stops as soon as it cannot find the one it asks for.
    if rd.find(paths::TASK_PROFILES).is_none() {
        rd.add(paths::TASK_PROFILES, 0o644, TASK_PROFILES.to_vec())?;
    }
    rd.add(paths::MTP_RC, 0o644, MTP_RC.to_vec())?;
    // On an unlocked device adbd keeps root when ro.secure is 0 and
    // lets any computer in without authorization when ro.adb.secure is
    // 0; init lets a later line of a property file override an earlier
    // one. update_engine refuses a package built before the recovery
    // itself unless both of the last two are set; the recovery checks
    // packages against the installed system instead.
    // Strip overridden `ro.*` keys from all recovery property files first so
    // init (which is first-write-wins for `ro.*`) picks up our values and leaves
    // version/patch levels unset for `adopt_installed_version`.
    let stock_props = &rd
        .find(paths::PROP_DEFAULT)
        .with_context(|| format!("{} is not in the ramdisk", paths::PROP_DEFAULT))?
        .data;
    let mut props = without(stock_props, &OVERRIDDEN_PROPS);
    props.extend_from_slice(b"\nro.secure=0\nro.adb.secure=0\nro.debuggable=1\nro.ota.allow_downgrade=true\n");
    rd.replace(paths::PROP_DEFAULT, props)?;
    for prop_file in ["system/build.prop", "vendor/build.prop"] {
        if let Some(entry) = rd.find(prop_file) {
            let cleaned = without(&entry.data, &OVERRIDDEN_PROPS);
            rd.replace(prop_file, cleaned)?;
        }
    }
    if let Some(entry) = rd.find("system/etc/init/hw/init.rc") {
        let patched = disable_phoenix_recovery(&entry.data);
        rd.replace("system/etc/init/hw/init.rc", patched)?;
    }
    Ok(())
}

/// Disable OPPO's `phoenix_recovery` 300s auto-reboot watchdog in recovery
/// `init.rc` so Skyward stays responsive across long recovery operations.
fn disable_phoenix_recovery(rc: &[u8]) -> Vec<u8> {
    let text = String::from_utf8_lossy(rc);
    let mut out = String::with_capacity(text.len() + 32);
    let mut in_stanza = false;
    let mut has_disabled = false;
    for line in text.split_inclusive('\n') {
        let trimmed = line.trim();
        if in_stanza {
            let is_option = (line.starts_with(' ') || line.starts_with('\t')) && !trimmed.is_empty() && !trimmed.starts_with('#');
            if !is_option {
                if !has_disabled {
                    out.push_str("    disabled\n");
                }
                in_stanza = false;
            } else {
                if trimmed == "critical" {
                    continue;
                }
                if trimmed == "disabled" {
                    has_disabled = true;
                }
                out.push_str(line);
                continue;
            }
        }
        if trimmed == "start phoenix_recovery" {
            let indent = &line[..line.len() - line.trim_start().len()];
            let ending = if line.ends_with('\n') { "\n" } else { "" };
            out.push_str(indent);
            out.push_str("# start phoenix_recovery");
            out.push_str(ending);
        } else if trimmed.starts_with("service phoenix_recovery ") || trimmed == "service phoenix_recovery" {
            out.push_str(line);
            if !line.ends_with('\n') {
                out.push('\n');
            }
            in_stanza = true;
            has_disabled = false;
        } else {
            out.push_str(line);
        }
    }
    if in_stanza && !has_disabled {
        out.push_str("    disabled\n");
    }
    out.into_bytes()
}

/// Remove regular files under stock recovery UI asset trees while leaving
/// directories intact so init rules such as `cp -af /res/OplusOS/. /res` still
/// succeed cleanly.
fn strip_stock_ui_assets(rd: &mut Ramdisk) -> (usize, usize) {
    const S_IFMT: u32 = 0o170000;
    const S_IFREG: u32 = 0o100000;
    let mut removed = 0usize;
    let mut removed_bytes = 0usize;
    rd.entries.retain(|e| {
        let is_reg = e.mode & S_IFMT == S_IFREG;
        let is_stock_ui = is_reg && (e.name.starts_with("res/OplusOS/") || e.name.starts_with("res/images/"));
        if is_stock_ui {
            removed += 1;
            removed_bytes += e.data.len();
            false
        } else {
            true
        }
    });
    (removed, removed_bytes)
}

/// Remove regular files from `rd` that already exist identically (same path,
/// mode, ownership, and contents) in any platform fragment (`type == 1`) of
/// `img`. Since the bootloader concatenates platform fragments ahead of the
/// recovery fragment, the kernel's unpacked rootfs remains identical.
fn deduplicate_against_platform(rd: &mut Ramdisk, img: &VendorBootImage, prefix_filter: Option<&str>) -> Result<(usize, usize)> {
    const S_IFMT: u32 = 0o170000;
    const S_IFREG: u32 = 0o100000;
    const RAMDISK_TYPE_PLATFORM: u32 = 1;

    let mut platform_entries = HashMap::new();
    for frag in img.ramdisks.iter().filter(|f| f.ramdisk_type == RAMDISK_TYPE_PLATFORM && !f.data.is_empty()) {
        let plat_rd = Ramdisk::decode(&frag.data)?;
        for e in plat_rd.entries {
            if e.mode & S_IFMT == S_IFREG {
                platform_entries.insert(e.name.clone(), e);
            }
        }
    }

    let mut removed = 0usize;
    let mut removed_bytes = 0usize;
    rd.entries.retain(|e| {
        let is_reg = e.mode & S_IFMT == S_IFREG;
        let prefix_matches = prefix_filter.is_none_or(|p| e.name.starts_with(p));
        let protected = e.name.starts_with("skyward/")
            || e.name == paths::RECOVERY
            || e.name == paths::PROP_DEFAULT
            || e.name == "system/build.prop"
            || e.name == "vendor/build.prop"
            || e.name == paths::MTP_RC;
        if is_reg
            && prefix_matches
            && !protected
            && let Some(p) = platform_entries.get(&e.name)
            && (p.mode, p.uid, p.gid, p.data.as_slice()) == (e.mode, e.uid, e.gid, e.data.as_slice())
        {
            removed += 1;
            removed_bytes += e.data.len();
            return false;
        }
        true
    });
    Ok((removed, removed_bytes))
}

fn try_foot_vendor(img: &mut VendorBootImage, rd: &Ramdisk, size: usize, max_ramdisk_size: Option<usize>) -> Result<Vec<u8>> {
    img.set_recovery_ramdisk(rd.encode()?)?;
    let bytes = img.to_bytes()?;
    if let Some(limit) = max_ramdisk_size {
        let vram: usize = img.ramdisks.iter().map(|r| r.data.len()).sum();
        ensure!(vram <= limit, "vendor ramdisk size {vram} exceeds limit {limit}");
    }
    avb::footed(&bytes, "vendor_boot", size, &Sha256::digest(&bytes))
}

fn pack_vendor_recovery(img: &mut VendorBootImage, rd: &mut Ramdisk, size: usize, max_ramdisk_size: Option<usize>) -> Result<Vec<u8>> {
    let mut attempt = try_foot_vendor(img, rd, size, max_ramdisk_size);
    if attempt.is_err() {
        let (removed, removed_bytes) = strip_stock_ui_assets(rd);
        if removed > 0 {
            eprintln!("trimmed {removed} stock UI entries ({removed_bytes} bytes) from recovery ramdisk to fit {size}-byte vendor_boot");
            attempt = try_foot_vendor(img, rd, size, max_ramdisk_size);
        }
    }
    for prefix in [Some("vendor/firmware/"), None] {
        if attempt.is_ok() {
            break;
        }
        let (removed, removed_bytes) = deduplicate_against_platform(rd, img, prefix)?;
        if removed > 0 {
            let scope = prefix.unwrap_or("all entries");
            eprintln!("deduplicated {removed} platform-identical entries ({removed_bytes} bytes, scope: {scope}) from recovery ramdisk");
            attempt = try_foot_vendor(img, rd, size, max_ramdisk_size);
        }
    }
    attempt
}

/// Write `bytes`, the image `img` makes, to `out`.
fn write(out: &Path, img: &BootImage, bytes: &[u8]) -> Result<()> {
    std::fs::write(out, bytes).with_context(|| format!("write {}", out.display()))?;
    println!(
        "wrote {} ({} bytes kernel, {} bytes ramdisk, {} bytes in all)",
        out.display(),
        img.kernel.len(),
        img.ramdisk.len(),
        bytes.len()
    );
    Ok(())
}

fn write_vendor(out: &Path, img: &VendorBootImage, bytes: &[u8]) -> Result<()> {
    std::fs::write(out, bytes).with_context(|| format!("write {}", out.display()))?;
    let rec_len = img.recovery_ramdisk().map(<[u8]>::len).unwrap_or(0);
    println!(
        "wrote {} ({} fragments, {} bytes recovery ramdisk, {} bytes dtb, {} bytes in all)",
        out.display(),
        img.ramdisks.len(),
        rec_len,
        img.dtb.len(),
        bytes.len()
    );
    Ok(())
}

fn list(image: &Path) -> Result<()> {
    let raw = std::fs::read(image).with_context(|| format!("read {}", image.display()))?;
    let ramdisk_bytes = if VendorBootImage::is_vendor_boot(&raw) {
        let img = VendorBootImage::parse(&raw)?;
        println!(
            "vendor_boot header v{}  page_size {}  dtb {} bytes  bootconfig {} bytes  {} fragments",
            img.header.header_version(),
            img.header.page_size,
            img.dtb.len(),
            img.bootconfig.len(),
            img.ramdisks.len()
        );
        for (i, frag) in img.ramdisks.iter().enumerate() {
            println!("  ramdisk[{i}] type={} name={:?} {} bytes", frag.ramdisk_type, frag.name, frag.data.len());
        }
        img.recovery_ramdisk()?.to_vec()
    } else {
        let img = BootImage::parse(&raw)?;
        let h = &img.header;
        println!(
            "header v{}  kernel {} bytes  ramdisk {} bytes  {:?}",
            h.header_version(),
            img.kernel.len(),
            img.ramdisk.len(),
            h.osversionpatch
        );
        img.ramdisk
    };
    if ramdisk_bytes.is_empty() {
        return Ok(());
    }
    let rd = Ramdisk::decode(&ramdisk_bytes)?;
    for e in &rd.entries {
        println!("{:06o} {:>5}:{:<5} {:>10}  {}", e.mode, e.uid, e.gid, e.data.len(), e.name);
    }
    println!("{} entries", rd.entries.len());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_lines_that_set_a_name_are_the_only_ones_left_out() {
        let props = b"ro.build.id=TQ\nro.build.version.release=13\nro.build.version.release_or_codename=13\nro.product.name=ishtar\n\
ro.vendor.build.security_patch=2026-10-01\nro.vendor.build.security_patch_level=1\n";
        let out = without(props, &BUILD_VERSION);
        let text = String::from_utf8(out).expect("property files are text");
        assert!(!text.contains("ro.build.version.release=13"));
        assert!(!text.contains("ro.vendor.build.security_patch=2026-10-01"), "the vendor partition's patch level is left out too");
        assert!(text.contains("ro.build.version.release_or_codename=13"), "a longer name is left alone");
        assert!(text.contains("ro.vendor.build.security_patch_level=1"), "a longer name is left alone");
        assert!(text.contains("ro.build.id=TQ") && text.contains("ro.product.name=ishtar"));
    }

    #[test]
    fn the_profiles_name_all_the_recovery_asks_for() {
        let profiles: serde_json::Value = serde_json::from_slice(TASK_PROFILES).expect("the profiles are JSON");
        let names = |key: &str| -> Vec<String> {
            profiles[key].as_array().expect("a list").iter().map(|p| p["Name"].as_str().expect("a name").to_string()).collect()
        };
        let (plain, aggregate) = (names("Profiles"), names("AggregateProfiles"));
        // What libprocessgroup asks for when a program sets its scheduling
        // policy, and what the recovery's own init scripts give logd.
        let asked = [
            "SCHED_SP_DEFAULT",
            "SCHED_SP_BACKGROUND",
            "SCHED_SP_FOREGROUND",
            "SCHED_SP_TOP_APP",
            "SCHED_SP_SYSTEM",
            "SCHED_SP_RT_APP",
            "CPUSET_SP_DEFAULT",
            "CPUSET_SP_BACKGROUND",
            "CPUSET_SP_FOREGROUND",
            "CPUSET_SP_TOP_APP",
            "CPUSET_SP_SYSTEM",
            "CPUSET_SP_RESTRICTED",
            "BlkIOBackground",
            "BlkIOForeground",
            "ServiceCapacityLow",
        ];
        for name in asked {
            assert!(plain.iter().chain(&aggregate).any(|n| n == name), "{name} is missing");
        }
        for a in profiles["AggregateProfiles"].as_array().expect("a list") {
            for part in a["Profiles"].as_array().expect("a list") {
                let part = part.as_str().expect("a name");
                assert!(plain.iter().any(|n| n == part), "{} is made of {part}, which is not a profile", a["Name"]);
            }
        }
    }

    #[test]
    fn without_strips_overridden_security_and_version_props() {
        let props = b"ro.secure=1\nro.adb.secure=1\nro.debuggable=0\nro.build.version.release=14\nro.product.name=ossi\n";
        let text = String::from_utf8(without(props, &OVERRIDDEN_PROPS)).expect("property files are text");
        assert!(!text.contains("ro.secure=1"));
        assert!(!text.contains("ro.adb.secure=1"));
        assert!(!text.contains("ro.debuggable=0"));
        assert!(!text.contains("ro.build.version.release=14"));
        assert!(text.contains("ro.product.name=ossi"));
    }

    #[test]
    fn the_partition_is_as_large_as_a_stock_image_ending_in_its_footer() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("recovery.img");
        let mut whole = vec![0u8; 8192];
        whole[8192 - 64..8192 - 60].copy_from_slice(b"AVBf");
        std::fs::write(&path, &whole).unwrap();
        assert_eq!(partition_size(&path).unwrap(), 8192);
        std::fs::write(&path, &whole[..8000]).unwrap();
        assert!(partition_size(&path).is_err(), "an image cut short of its partition's end");
        std::fs::write(&path, b"AVBf").unwrap();
        assert!(partition_size(&path).is_err(), "too short to end in a footer");
    }

    #[test]
    fn a_file_without_a_last_newline_keeps_its_last_line() {
        let out = without(b"a=1\nro.build.version.release=13", &BUILD_VERSION);
        assert_eq!(out, b"a=1\n");
        let kept = without(b"a=1\nb=2", &BUILD_VERSION);
        assert_eq!(kept, b"a=1\nb=2");
    }

    #[test]
    fn deduplicate_against_platform_drops_only_identical_platform_files() {
        let mut plat = Ramdisk { entries: Vec::new() };
        plat.add("vendor/firmware/same.bin", 0o644, b"identical".to_vec()).unwrap();
        plat.add("vendor/firmware/diff.bin", 0o644, b"platform-v1".to_vec()).unwrap();
        plat.add("system/bin/recovery", 0o755, b"same-payload".to_vec()).unwrap();
        plat.add("skyward/device.toml", 0o644, b"cfg".to_vec()).unwrap();
        let plat_bytes = skyward_bootimg::lz4_legacy(&plat.archive().unwrap());

        let mut raw = vec![0u8; 4096];
        raw[0..8].copy_from_slice(b"VNDRBOOT");
        raw[8..12].copy_from_slice(&4u32.to_le_bytes());
        raw[12..16].copy_from_slice(&4096u32.to_le_bytes());
        raw[24..28].copy_from_slice(&(plat_bytes.len() as u32).to_le_bytes());
        raw[2096..2100].copy_from_slice(&2128u32.to_le_bytes());
        raw[2112..2116].copy_from_slice(&108u32.to_le_bytes());
        raw[2116..2120].copy_from_slice(&1u32.to_le_bytes());
        raw[2120..2124].copy_from_slice(&108u32.to_le_bytes());
        raw.extend_from_slice(&plat_bytes);
        raw.resize(raw.len().div_ceil(4096) * 4096, 0);
        let mut entry = vec![0u8; 108];
        entry[0..4].copy_from_slice(&(plat_bytes.len() as u32).to_le_bytes());
        entry[8..12].copy_from_slice(&1u32.to_le_bytes());
        raw.extend_from_slice(&entry);
        raw.resize(raw.len().div_ceil(4096) * 4096, 0);
        let img = VendorBootImage::parse(&raw).unwrap();

        let mut rec = Ramdisk { entries: Vec::new() };
        rec.add("vendor/firmware/same.bin", 0o644, b"identical".to_vec()).unwrap();
        rec.add("vendor/firmware/diff.bin", 0o644, b"recovery-v2".to_vec()).unwrap();
        rec.add("vendor/firmware/rec_only.bin", 0o644, b"only-rec".to_vec()).unwrap();
        rec.add("system/bin/recovery", 0o755, b"same-payload".to_vec()).unwrap();
        rec.add("skyward/device.toml", 0o644, b"cfg".to_vec()).unwrap();

        let (count, bytes) = deduplicate_against_platform(&mut rec, &img, Some("vendor/firmware/")).unwrap();
        assert_eq!((count, bytes), (1, b"identical".len()));
        assert!(rec.find("vendor/firmware/same.bin").is_none());
        assert!(rec.find("vendor/firmware").is_some(), "directory entry stays");
        assert!(rec.find("vendor/firmware/diff.bin").is_some(), "differing file stays");
        assert!(rec.find("vendor/firmware/rec_only.bin").is_some(), "recovery-only file stays");
        assert!(rec.find(paths::RECOVERY).is_some(), "protected recovery binary stays");
        assert!(rec.find(paths::CONFIG).is_some(), "protected skyward config stays");
    }

    #[test]
    fn disable_phoenix_recovery_comments_start_and_disables_service() {
        let rc = b"on init\n    start servicemanager\n    #ifdef OPLUS_FEATURE_PHOENIX_RECOVERY\n    start phoenix_recovery\n    #endif\n\n#ifdef OPLUS_FEATURE_PHOENIX_RECOVERY\nservice phoenix_recovery /system/bin/phoenix_recovery\n    critical\n    seclabel u:r:recovery:s0\n#endif\n";
        let out = String::from_utf8(disable_phoenix_recovery(rc)).unwrap();
        assert!(out.contains("    # start phoenix_recovery\n"));
        assert!(!out.contains("\n    start phoenix_recovery\n"));
        assert!(!out.contains("    critical\n"));
        assert!(out.contains("service phoenix_recovery /system/bin/phoenix_recovery\n    seclabel u:r:recovery:s0\n    disabled\n#endif"));
        assert!(out.contains("    start servicemanager\n"));
    }
    #[test]
    fn a_handoff_program_goes_in_front_of_the_original_init() {
        let mut rd = Ramdisk { entries: Vec::new() };
        rd.add("init", 0o750, b"old init".to_vec()).unwrap();
        rd.add("init.real", 0o700, b"real init".to_vec()).unwrap();
        handoff_in_front(&mut rd, b"\x7fELF handoff", Path::new("stock.img")).unwrap();
        assert_eq!(rd.find("init").unwrap().data, b"\x7fELF handoff");
        assert_eq!(rd.find("init").unwrap().mode, 0o100755);
        assert_eq!(rd.find("init.next").unwrap().data, b"old init");
        assert_eq!(rd.find("init.next").unwrap().mode, 0o100750, "the original keeps its mode");
        assert_eq!(rd.find("init.real").unwrap().data, b"real init");
        assert!(handoff_in_front(&mut rd, b"\x7fELF again", Path::new("stock.img")).is_err(), "a handoff is not put in front twice");
    }

}
