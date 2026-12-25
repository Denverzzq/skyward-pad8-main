//! The store of boot sets: after its header, three entries of the boot
//! partition's bytes, then init_boot's, and (where the store holds it)
//! vendor_boot's. The installed system's saves take turns between the first
//! two, so that the last whole one stays while the next is written; the
//! other system's is the third.

use crate::state::{Saved, Store, Written};
use anyhow::{ensure, Context, Result};
use sha2::{Digest, Sha256};
use skyward_block::area::HEADER;
use skyward_vab::Slot;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

pub const ENTRIES: u64 = 3;
/// The entry the other system's boot set is in.
pub const OTHER: u32 = 2;
/// The partitions a boot set fills.
pub const BOOT: &str = "boot";
pub const INIT_BOOT: &str = "init_boot";
pub const VENDOR_BOOT: &str = "vendor_boot";
const CHUNK: usize = 1 << 20;

impl Store {
    /// The bytes a store takes for partitions of these sizes.
    pub fn size_for(boot: u64, init_boot: u64, vendor_boot: u64) -> u64 {
        HEADER + ENTRIES * (boot + init_boot + vendor_boot)
    }

    /// Where `entry` starts in the store.
    fn offset(&self, entry: u32) -> u64 {
        HEADER + u64::from(entry) * (self.boot + self.init_boot + self.vendor_boot)
    }

    /// The entry the installed system's next save goes to: the one its last
    /// save is not in.
    pub fn next_save(last: Option<&Saved>) -> u32 {
        match last {
            Some(s) if s.entry == 0 => 1,
            _ => 0,
        }
    }
}

/// The partition `name` of `slot` among the links in `dir`.
pub fn partition(dir: &Path, name: &str, slot: Slot) -> PathBuf {
    dir.join(format!("{name}{}", slot.suffix()))
}

/// Copy `len` bytes from `from` to `to` where it stands, returning their
/// SHA-256.
fn copy(from: &mut dyn Read, to: &mut File, len: u64) -> Result<String> {
    let mut buf = vec![0u8; CHUNK];
    let mut sum = Sha256::new();
    let mut left = len;
    while left > 0 {
        let n = left.min(CHUNK as u64) as usize;
        from.read_exact(&mut buf[..n]).context("read")?;
        to.write_all(&buf[..n]).context("write")?;
        sum.update(&buf[..n]);
        left -= n as u64;
    }
    Ok(hex::encode(sum.finalize()))
}

/// The SHA-256 of `len` bytes of `f` from `at`, read past any pages cached
/// of it.
fn sum(f: &mut File, at: u64, len: u64) -> Result<String> {
    skyward_block::drop_cache(f)?;
    f.seek(SeekFrom::Start(at))?;
    let mut buf = vec![0u8; CHUNK];
    let mut sum = Sha256::new();
    let mut left = len;
    while left > 0 {
        let n = left.min(CHUNK as u64) as usize;
        f.read_exact(&mut buf[..n]).context("read")?;
        sum.update(&buf[..n]);
        left -= n as u64;
    }
    Ok(hex::encode(sum.finalize()))
}

fn open(path: &Path, write: bool) -> Result<File> {
    OpenOptions::new().read(true).write(write).open(path).with_context(|| format!("open {}", path.display()))
}

/// The partitions of `slot` a boot set fills, by name, with the bytes each
/// holds and where in an entry it goes.
fn parts(store: &Store, dir: &Path, slot: Slot) -> Vec<(&'static str, PathBuf, u64, u64)> {
    let mut parts = vec![(BOOT, partition(dir, BOOT, slot), store.boot, 0)];
    if store.init_boot > 0 {
        parts.push((INIT_BOOT, partition(dir, INIT_BOOT, slot), store.init_boot, store.boot));
    }
    if store.vendor_boot > 0 {
        parts.push((VENDOR_BOOT, partition(dir, VENDOR_BOOT, slot), store.vendor_boot, store.boot + store.init_boot));
    }
    parts
}

/// Copy the boot set in the partitions of `slot`, among the links in
/// `dir`, into `entry` of the store at `device`, and read the entry back.
pub fn save(store: &Store, device: &Path, entry: u32, dir: &Path, slot: Slot) -> Result<Saved> {
    let mut out = open(device, true)?;
    let (mut boot, mut init_boot, mut vendor_boot) = (String::new(), String::new(), String::new());
    for (name, path, len, within) in parts(store, dir, slot) {
        let mut from = open(&path, false)?;
        skyward_block::drop_cache(&from)?;
        out.seek(SeekFrom::Start(store.offset(entry) + within))?;
        let digest = copy(&mut from, &mut out, len).with_context(|| format!("copy {} into the store", path.display()))?;
        match name {
            BOOT => boot = digest,
            INIT_BOOT => init_boot = digest,
            VENDOR_BOOT => vendor_boot = digest,
            _ => unreachable!(),
        }
    }
    out.sync_all().with_context(|| format!("sync {}", device.display()))?;
    let saved = Saved { entry, boot, init_boot, vendor_boot };
    check(store, device, &saved)?;
    Ok(saved)
}

/// Check that the entry `saved` names still holds what was saved in it.
pub fn check(store: &Store, device: &Path, saved: &Saved) -> Result<()> {
    let mut f = open(device, false)?;
    let at = store.offset(saved.entry);
    ensure!(sum(&mut f, at, store.boot)? == saved.boot, "the store's entry {} holds another boot image than was saved", saved.entry);
    if store.init_boot > 0 {
        ensure!(sum(&mut f, at + store.boot, store.init_boot)? == saved.init_boot, "the store's entry {} holds another init_boot image than was saved", saved.entry);
    }
    if store.vendor_boot > 0 {
        ensure!(
            sum(&mut f, at + store.boot + store.init_boot, store.vendor_boot)? == saved.vendor_boot,
            "the store's entry {} holds another vendor_boot image than was saved",
            saved.entry
        );
    }
    Ok(())
}

/// The init_boot image of the boot set `saved` names, once the store is
/// found to hold it whole, with the zeros after it to its partition's size.
pub fn init_boot(store: &Store, device: &Path, saved: &Saved) -> Result<Vec<u8>> {
    let mut f = open(device, false)?;
    skyward_block::drop_cache(&f)?;
    f.seek(SeekFrom::Start(store.offset(saved.entry) + store.boot))?;
    let mut image = vec![0u8; store.init_boot as usize];
    f.read_exact(&mut image).with_context(|| format!("read {}", device.display()))?;
    ensure!(hex::encode(Sha256::digest(&image)) == saved.init_boot, "the store's entry {} holds another init_boot image than was saved", saved.entry);
    Ok(image)
}

/// What the boot partitions of `slot`, among the links in `dir`, hold now:
/// the SHA-256 of each, whole.
pub fn held(store: &Store, dir: &Path, slot: Slot) -> Result<Written> {
    let (mut boot, mut init_boot, mut vendor_boot) = (String::new(), String::new(), String::new());
    for (name, path, len, _) in parts(store, dir, slot) {
        let digest = sum(&mut open(&path, false)?, 0, len).with_context(|| format!("read {}", path.display()))?;
        match name {
            BOOT => boot = digest,
            INIT_BOOT => init_boot = digest,
            VENDOR_BOOT => vendor_boot = digest,
            _ => unreachable!(),
        }
    }
    Ok(Written { boot, init_boot, vendor_boot })
}

/// Write the boot set `saved` names into the partitions of `slot`, once the
/// store is found to hold it whole, and read each back; with `init_boot`,
/// that image goes into the init_boot partition in place of the one stored.
/// Writes strictly in the order `init_boot` -> `vendor_boot` -> `boot`
/// (kernel last) so a mid-switch power loss minimizes kernel/DTB mismatch.
/// Gives what the partitions hold once written.
pub fn restore(store: &Store, device: &Path, saved: &Saved, dir: &Path, slot: Slot, init_boot: Option<&[u8]>) -> Result<Written> {
    check(store, device, saved)?;
    if let Some(image) = init_boot {
        ensure!(store.init_boot > 0, "the phone has no init_boot partition for an init_boot image");
        ensure!(image.len() as u64 <= store.init_boot, "the init_boot image takes {} bytes, more than the {} of the init_boot partition", image.len(), store.init_boot);
    }
    let mut from = open(device, false)?;
    let mut ordered = Vec::with_capacity(3);
    if store.init_boot > 0 {
        ordered.push((INIT_BOOT, partition(dir, INIT_BOOT, slot), store.init_boot, store.boot, &saved.init_boot));
    }
    if store.vendor_boot > 0 {
        ordered.push((VENDOR_BOOT, partition(dir, VENDOR_BOOT, slot), store.vendor_boot, store.boot + store.init_boot, &saved.vendor_boot));
    }
    ordered.push((BOOT, partition(dir, BOOT, slot), store.boot, 0, &saved.boot));
    let (mut boot_sum, mut init_sum, mut vendor_sum) = (String::new(), String::new(), String::new());
    for (name, path, len, within, want) in ordered {
        let mut out = open(&path, true)?;
        let written = match init_boot.filter(|_| name == INIT_BOOT) {
            Some(image) => {
                let mut padded = image.chain(io::repeat(0).take(len - image.len() as u64));
                copy(&mut padded, &mut out, len).with_context(|| format!("write {}", path.display()))?
            }
            None => {
                from.seek(SeekFrom::Start(store.offset(saved.entry) + within))?;
                copy(&mut from, &mut out, len).with_context(|| format!("write {}", path.display()))?;
                want.clone()
            }
        };
        out.sync_all().with_context(|| format!("sync {}", path.display()))?;
        ensure!(sum(&mut out, 0, len)? == written, "{} reads back different from what was written", path.display());
        match name {
            BOOT => boot_sum = written,
            INIT_BOOT => init_sum = written,
            VENDOR_BOOT => vendor_sum = written,
            _ => unreachable!(),
        }
    }
    Ok(Written { boot: boot_sum, init_boot: init_sum, vendor_boot: vendor_sum })
}

/// Write a boot set made up of `boot` (`boot_len` bytes), `init_boot`, and
/// (when `store.vendor_boot > 0`) `vendor_boot` into `entry` of the store,
/// each followed by zeros to its partition's size, and read the entry back.
pub fn put(
    store: &Store,
    device: &Path,
    entry: u32,
    boot: &mut dyn Read,
    boot_len: u64,
    init_boot: &[u8],
    vendor_boot: Option<(&mut dyn Read, u64)>,
) -> Result<Saved> {
    ensure!(boot_len <= store.boot, "the boot image takes {boot_len} bytes, more than the {} of the boot partition", store.boot);
    ensure!(init_boot.len() as u64 <= store.init_boot, "the init_boot image takes {} bytes, more than the {} of the init_boot partition", init_boot.len(), store.init_boot);
    match (&vendor_boot, store.vendor_boot) {
        (Some((_, len)), 0) => anyhow::bail!("the store has no room for a vendor_boot image of {len} bytes"),
        (Some((_, len)), max) => ensure!(*len <= max, "the vendor_boot image takes {len} bytes, more than the {max} of the vendor_boot partition"),
        (None, 0) => {}
        (None, max) => anyhow::bail!("the store holds vendor_boot ({max} bytes), so a vendor_boot image is required"),
    }
    let mut out = open(device, true)?;
    out.seek(SeekFrom::Start(store.offset(entry)))?;
    let boot_sum = copy(&mut boot.take(boot_len).chain(io::repeat(0).take(store.boot - boot_len)), &mut out, store.boot)?;
    let init_sum = copy(&mut init_boot.chain(io::repeat(0).take(store.init_boot - init_boot.len() as u64)), &mut out, store.init_boot)?;
    let vendor_sum = match vendor_boot {
        Some((vb, vb_len)) => copy(&mut vb.take(vb_len).chain(io::repeat(0).take(store.vendor_boot - vb_len)), &mut out, store.vendor_boot)?,
        None => String::new(),
    };
    out.sync_all().with_context(|| format!("sync {}", device.display()))?;
    let saved = Saved {
        entry,
        boot: boot_sum,
        init_boot: if store.init_boot > 0 { init_sum } else { String::new() },
        vendor_boot: vendor_sum,
    };
    check(store, device, &saved)?;
    Ok(saved)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::state::tests::area;

    /// A 3-partition store over a file the size it takes, with boot=8 KiB,
    /// init_boot=16 KiB, vendor_boot=12 KiB, and all three partitions of both
    /// slots in `dir`, each filled with one byte.
    pub fn bench(dir: &Path) -> (Store, PathBuf) {
        let store = Store {
            area: area("/data/skyward/systems/store", Store::size_for(8192, 16384, 12288)),
            boot: 8192,
            init_boot: 16384,
            vendor_boot: 12288,
        };
        let device = dir.join("store");
        std::fs::write(&device, vec![0u8; store.area.size as usize]).unwrap();
        for (name, len, fill) in [
            ("boot_a", 8192, 0xa1),
            ("init_boot_a", 16384, 0xa2),
            ("vendor_boot_a", 12288, 0xa3),
            ("boot_b", 8192, 0xb1),
            ("init_boot_b", 16384, 0xb2),
            ("vendor_boot_b", 12288, 0xb3),
        ] {
            std::fs::write(dir.join(name), vec![fill; len]).unwrap();
        }
        (store, device)
    }

    #[test]
    fn a_boot_set_saved_goes_back_whole_into_the_partitions() {
        let dir = tempfile::tempdir().unwrap();
        let (store, device) = bench(dir.path());
        let saved = save(&store, &device, 1, dir.path(), Slot::A).unwrap();
        assert_eq!(saved.entry, 1);
        std::fs::write(dir.path().join("boot_a"), vec![0u8; 8192]).unwrap();
        std::fs::write(dir.path().join("init_boot_a"), vec![0u8; 16384]).unwrap();
        std::fs::write(dir.path().join("vendor_boot_a"), vec![0u8; 12288]).unwrap();
        restore(&store, &device, &saved, dir.path(), Slot::A, None).unwrap();
        assert_eq!(std::fs::read(dir.path().join("boot_a")).unwrap(), vec![0xa1; 8192]);
        assert_eq!(std::fs::read(dir.path().join("init_boot_a")).unwrap(), vec![0xa2; 16384]);
        assert_eq!(std::fs::read(dir.path().join("vendor_boot_a")).unwrap(), vec![0xa3; 12288]);
        assert_eq!(std::fs::read(dir.path().join("boot_b")).unwrap(), vec![0xb1; 8192], "the other slot left alone");
        assert_eq!(std::fs::read(dir.path().join("vendor_boot_b")).unwrap(), vec![0xb3; 12288], "the other slot left alone");
        let bytes = std::fs::read(&device).unwrap();
        assert!(bytes[..HEADER as usize + 36864].iter().all(|&b| b == 0), "entry 0 and the header untouched");
    }

    #[test]
    fn a_damaged_entry_is_never_written_into_the_partitions() {
        let dir = tempfile::tempdir().unwrap();
        let (store, device) = bench(dir.path());
        let saved = save(&store, &device, 0, dir.path(), Slot::B).unwrap();
        let mut bytes = std::fs::read(&device).unwrap();
        bytes[HEADER as usize + 100] ^= 1;
        std::fs::write(&device, bytes).unwrap();
        assert!(restore(&store, &device, &saved, dir.path(), Slot::A, None).is_err());
        assert!(restore(&store, &device, &saved, dir.path(), Slot::A, Some(&[3u8; 200])).is_err());
        assert_eq!(std::fs::read(dir.path().join("boot_a")).unwrap(), vec![0xa1; 8192], "the partitions stay as they were");
        assert_eq!(std::fs::read(dir.path().join("vendor_boot_a")).unwrap(), vec![0xa3; 12288], "the partitions stay as they were");
    }

    #[test]
    fn an_init_boot_image_given_goes_in_place_of_the_one_stored() {
        let dir = tempfile::tempdir().unwrap();
        let (store, device) = bench(dir.path());
        let saved = put(&store, &device, OTHER, &mut &[7u8; 8192][..], 8192, &[9u8; 100], Some((&mut &[5u8; 4096][..], 4096))).unwrap();
        let stored = init_boot(&store, &device, &saved).unwrap();
        assert_eq!((&stored[..100], stored[100..].iter().all(|&b| b == 0), stored.len()), (&[9u8; 100][..], true, 16384), "the image stored, whole");
        restore(&store, &device, &saved, dir.path(), Slot::A, Some(&[3u8; 200])).unwrap();
        assert_eq!(std::fs::read(dir.path().join("boot_a")).unwrap(), vec![7u8; 8192], "the boot image as stored");
        let init = std::fs::read(dir.path().join("init_boot_a")).unwrap();
        assert_eq!((&init[..200], init[200..].iter().all(|&b| b == 0)), (&[3u8; 200][..], true), "padded to its partition");
        let vb = std::fs::read(dir.path().join("vendor_boot_a")).unwrap();
        assert_eq!((&vb[..4096], vb[4096..].iter().all(|&b| b == 0)), (&[5u8; 4096][..], true), "vendor_boot padded to its partition");
        check(&store, &device, &saved).unwrap();
        assert!(restore(&store, &device, &saved, dir.path(), Slot::B, Some(&[3u8; 16385])).is_err());
        assert_eq!(
            (std::fs::read(dir.path().join("boot_b")).unwrap(), std::fs::read(dir.path().join("init_boot_b")).unwrap(), std::fs::read(dir.path().join("vendor_boot_b")).unwrap()),
            (vec![0xb1; 8192], vec![0xb2; 16384], vec![0xb3; 12288]),
            "nothing written for an image too large"
        );
    }

    #[test]
    fn an_init_boot_image_damaged_in_the_store_is_not_read() {
        let dir = tempfile::tempdir().unwrap();
        let (store, device) = bench(dir.path());
        let saved = put(&store, &device, OTHER, &mut &[7u8; 8192][..], 8192, &[9u8; 100], Some((&mut &[5u8; 4096][..], 4096))).unwrap();
        let mut bytes = std::fs::read(&device).unwrap();
        bytes[(store.offset(OTHER) + store.boot + 50) as usize] ^= 1;
        std::fs::write(&device, bytes).unwrap();
        assert!(init_boot(&store, &device, &saved).is_err());
    }

    #[test]
    fn a_new_boot_set_is_padded_to_its_partitions() {
        let dir = tempfile::tempdir().unwrap();
        let (store, device) = bench(dir.path());
        let saved = put(&store, &device, OTHER, &mut &[7u8; 5000][..], 5000, &[9u8; 100], Some((&mut &[6u8; 3000][..], 3000))).unwrap();
        restore(&store, &device, &saved, dir.path(), Slot::B, None).unwrap();
        let boot = std::fs::read(dir.path().join("boot_b")).unwrap();
        assert_eq!((&boot[..5000], &boot[5000..]), (&[7u8; 5000][..], &[0u8; 3192][..]));
        let init = std::fs::read(dir.path().join("init_boot_b")).unwrap();
        assert_eq!((&init[..100], init[100..].iter().all(|&b| b == 0)), (&[9u8; 100][..], true));
        let vb = std::fs::read(dir.path().join("vendor_boot_b")).unwrap();
        assert_eq!((&vb[..3000], vb[3000..].iter().all(|&b| b == 0)), (&[6u8; 3000][..], true));
        assert!(put(&store, &device, OTHER, &mut &[7u8; 9000][..], 9000, &[], Some((&mut &[6u8; 100][..], 100))).is_err(), "larger than the boot partition");
        assert!(put(&store, &device, OTHER, &mut &[7u8; 100][..], 100, &[], Some((&mut &[6u8; 13000][..], 13000))).is_err(), "larger than the vendor_boot partition");
        assert!(put(&store, &device, OTHER, &mut &[7u8; 100][..], 100, &[], None).is_err(), "missing vendor_boot for a 3-partition store");
    }

    #[test]
    fn the_installed_systems_saves_take_turns() {
        assert_eq!(Store::next_save(None), 0);
        assert_eq!(Store::next_save(Some(&Saved { entry: 0, boot: String::new(), init_boot: String::new(), vendor_boot: String::new() })), 1);
        assert_eq!(Store::next_save(Some(&Saved { entry: 1, boot: String::new(), init_boot: String::new(), vendor_boot: String::new() })), 0);
    }

    #[test]
    fn yupei_store_size_budget_is_600_mib_plus_header() {
        assert_eq!(Store::size_for(96 << 20, 8 << 20, 96 << 20), HEADER + (600 << 20));
    }

    #[test]
    fn restore_writes_init_boot_then_vendor_boot_then_boot() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let (store, device) = bench(dir.path());
        let saved = put(&store, &device, OTHER, &mut &[7u8; 8192][..], 8192, &[9u8; 16384], Some((&mut &[5u8; 12288][..], 12288))).unwrap();

        // Make boot_a read-only: init_boot_a and vendor_boot_a are written first,
        // then opening boot_a fails before boot_a is touched.
        std::fs::set_permissions(dir.path().join("boot_a"), std::fs::Permissions::from_mode(0o444)).unwrap();
        assert!(restore(&store, &device, &saved, dir.path(), Slot::A, None).is_err());
        assert_eq!(std::fs::read(dir.path().join("init_boot_a")).unwrap(), vec![9u8; 16384], "init_boot written first");
        assert_eq!(std::fs::read(dir.path().join("vendor_boot_a")).unwrap(), vec![5u8; 12288], "vendor_boot written second");
        assert_eq!(std::fs::read(dir.path().join("boot_a")).unwrap(), vec![0xa1; 8192], "boot attempted last");
        std::fs::set_permissions(dir.path().join("boot_a"), std::fs::Permissions::from_mode(0o644)).unwrap();

        // Make vendor_boot_b read-only: init_boot_b is written first, then
        // opening vendor_boot_b fails before vendor_boot_b or boot_b are touched.
        std::fs::set_permissions(dir.path().join("vendor_boot_b"), std::fs::Permissions::from_mode(0o444)).unwrap();
        assert!(restore(&store, &device, &saved, dir.path(), Slot::B, None).is_err());
        assert_eq!(std::fs::read(dir.path().join("init_boot_b")).unwrap(), vec![9u8; 16384], "init_boot written first");
        assert_eq!(std::fs::read(dir.path().join("vendor_boot_b")).unwrap(), vec![0xb3; 12288], "vendor_boot untouched on failure");
        assert_eq!(std::fs::read(dir.path().join("boot_b")).unwrap(), vec![0xb1; 8192], "boot untouched on vendor_boot failure");
        std::fs::set_permissions(dir.path().join("vendor_boot_b"), std::fs::Permissions::from_mode(0o644)).unwrap();
    }

    #[test]
    fn a_damaged_vendor_boot_in_the_store_is_never_written() {
        let dir = tempfile::tempdir().unwrap();
        let (store, device) = bench(dir.path());
        let saved = save(&store, &device, 0, dir.path(), Slot::B).unwrap();
        let mut bytes = std::fs::read(&device).unwrap();
        bytes[(store.offset(0) + store.boot + store.init_boot + 64) as usize] ^= 1;
        std::fs::write(&device, bytes).unwrap();
        assert!(check(&store, &device, &saved).is_err());
        assert!(restore(&store, &device, &saved, dir.path(), Slot::A, None).is_err());
        assert_eq!(std::fs::read(dir.path().join("init_boot_a")).unwrap(), vec![0xa2; 16384]);
        assert_eq!(std::fs::read(dir.path().join("vendor_boot_a")).unwrap(), vec![0xa3; 12288]);
        assert_eq!(std::fs::read(dir.path().join("boot_a")).unwrap(), vec![0xa1; 8192]);
    }

    #[test]
    fn a_legacy_two_partition_store_still_saves_and_restores_without_vendor_boot() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store { area: area("/data/skyward/systems/store", Store::size_for(8192, 16384, 0)), boot: 8192, init_boot: 16384, vendor_boot: 0 };
        let device = dir.path().join("store");
        std::fs::write(&device, vec![0u8; store.area.size as usize]).unwrap();
        std::fs::write(dir.path().join("boot_a"), vec![0xa1; 8192]).unwrap();
        std::fs::write(dir.path().join("init_boot_a"), vec![0xa2; 16384]).unwrap();

        let saved = save(&store, &device, 0, dir.path(), Slot::A).unwrap();
        assert!(saved.vendor_boot.is_empty());
        assert!(put(&store, &device, OTHER, &mut &[7u8; 8192][..], 8192, &[9u8; 100], Some((&mut &[1u8; 16][..], 16))).is_err());
        let other = put(&store, &device, OTHER, &mut &[7u8; 8192][..], 8192, &[9u8; 100], None).unwrap();
        let written = restore(&store, &device, &other, dir.path(), Slot::A, None).unwrap();
        assert!(written.vendor_boot.is_empty());
        assert_eq!(written, held(&store, dir.path(), Slot::A).unwrap());
        restore(&store, &device, &saved, dir.path(), Slot::A, None).unwrap();
        assert_eq!(std::fs::read(dir.path().join("boot_a")).unwrap(), vec![0xa1; 8192]);
        assert_eq!(std::fs::read(dir.path().join("init_boot_a")).unwrap(), vec![0xa2; 16384]);
    }
}
