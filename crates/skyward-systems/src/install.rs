//! Installing the other system from its package, switching between the
//! systems on the phone, and taking the other system away again.

use crate::state::{State, Store};
use crate::store;
use crate::{Held, Named, Other, Overview};
use anyhow::{Context, Result};
use sha2::{Digest, Sha256};
use skyward_block::area::HEADER;
use skyward_vab::Slot;
use std::fs::File;
use std::io::Read;
use std::path::Path;

/// Where the areas' files are, in the data partition.
pub const FOLDER: &str = "/data/skyward/systems";
/// The devices the store and a root are laid out as while they are written.
pub const STORE_DEVICE: &str = "skyward-store";
pub const ROOT_DEVICE: &str = "skyward-root";
/// The gigabyte the pages count sizes in.
const GB: u64 = 1_000_000_000;
/// The sizes a root is offered in, in gigabytes, past what it least takes.
const OFFERED: [u64; 6] = [8, 16, 32, 64, 128, 256];

/// How far an install has come.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// Setting room aside in the data partition: the bytes so far, of all.
    Allocating { done: u64, total: u64 },
    /// Writing the root image, then reading it back.
    Writing { done: u64, total: u64 },
    /// Putting the boot set in the store.
    Finishing,
}

/// The room the data partition has for a system's root, of `free` bytes
/// free: less the store where none is made yet, and less a super's worth,
/// which the installed system's updates keep for themselves, as Android
/// keeps it from its dynamic systems.
pub fn room(free: u64, store: u64, super_size: u64) -> u64 {
    free.saturating_sub(store + super_size + HEADER)
}

/// The sizes offered for a root that takes at least `least` bytes, with
/// `room` bytes to spare: what it least takes in whole gigabytes, and the
/// usual sizes past that, as far as there is room. The area made for one
/// is rounded up to its filesystem's blocks.
pub fn sizes(least: u64, room: u64) -> Vec<u64> {
    let first = least.div_ceil(GB).max(1);
    std::iter::once(first).chain(OFFERED.into_iter().filter(|&s| s > first)).map(|s| s * GB).filter(|&s| s <= room).collect()
}

/// What the pages show of the systems, from the state and the installed
/// system's name; `changed` says whether its vendor_boot or dtbo differ
/// from when the other system was installed, and `held` what the boot
/// partitions hold.
pub fn overview(state: &State, installed: Named, changed: bool, held: Held) -> Overview {
    Overview {
        installed,
        other: state.system.as_ref().map(|s| Other { id: s.id.clone(), name: s.name.clone(), version: s.version.clone(), size: s.root.size - HEADER }),
        other_starts: state.occupied.is_some(),
        changed,
        held,
    }
}

impl Store {
    /// A store's bytes for the phone's partitions, where the store is not
    /// made yet; none where it is.
    pub fn needed(state: &State, boot: u64, init_boot: u64, vendor_boot: u64) -> u64 {
        match state.store {
            Some(_) => 0,
            None => Store::size_for(boot, init_boot, vendor_boot),
        }
    }
}

/// The SHA-256 of all of a partition.
fn sum_of(path: &Path) -> Result<String> {
    let mut f = File::open(path).with_context(|| format!("open {}", path.display()))?;
    skyward_block::drop_cache(&f)?;
    let mut sum = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = f.read(&mut buf).with_context(|| format!("read {}", path.display()))?;
        if n == 0 {
            break;
        }
        sum.update(&buf[..n]);
    }
    Ok(hex::encode(sum.finalize()))
}

/// Whether the installed system's dtbo (and vendor_boot when the other system
/// does not bring its own) in `slot` among the links in `by_name` differ from
/// when the other system was installed.
pub fn changed_in(state: &State, by_name: &Path, slot: Slot) -> Result<bool> {
    let Some(system) = &state.system else { return Ok(false) };
    let dtbo = sum_of(&store::partition(by_name, "dtbo", slot))? != system.dtbo;
    if system.own_vendor_boot {
        return Ok(dtbo);
    }
    Ok(sum_of(&store::partition(by_name, store::VENDOR_BOOT, slot))? != system.vendor_boot || dtbo)
}

#[cfg(target_os = "android")]
pub use sys::*;

#[cfg(target_os = "android")]
mod sys {
    use super::*;
    use crate::boot::{self, Start};
    use crate::package::{Contents, BOOT, INIT_BOOT, ROOT, VENDOR_BOOT};
    use crate::state::{System, Who, PATH};
    use crate::store::OTHER;
    use crate::switch::{self, Places};
    use anyhow::ensure;
    use skyward_block::area::{self, Area};
    use skyward_block::{dm, BY_NAME};
    use std::fs::{self, OpenOptions};
    use std::io::{Seek, SeekFrom, Write};
    use std::path::PathBuf;
    use zip::ZipArchive;

    const CHUNK: usize = 1 << 20;

    fn by_name() -> &'static Path {
        Path::new(BY_NAME)
    }

    /// Where the data partition is mounted.
    const DATA: &str = "/data";

    fn data() -> &'static Path {
        Path::new(DATA)
    }

    /// The bytes free in the data partition's filesystem.
    pub fn free() -> Result<u64> {
        Ok(skyward_block::mount::space(data()).context("look at the room in the data partition")?.available)
    }

    fn vendor_boot_size(slot: Slot) -> Result<u64> {
        let path = store::partition(by_name(), store::VENDOR_BOOT, slot);
        if path.exists() {
            skyward_block::size_bytes(path)
        } else {
            Ok(0)
        }
    }

    /// The room for a root, in the data partition as it is now.
    pub fn room_now(slot: Slot) -> Result<u64> {
        let state = state()?;
        let size = |name: &str| skyward_block::size_bytes(store::partition(by_name(), name, slot));
        let needed = Store::needed(&state, size(store::BOOT)?, size(store::INIT_BOOT)?, vendor_boot_size(slot)?);
        Ok(room(free()?, needed, skyward_block::size_bytes(by_name().join("super"))?))
    }

    /// Lay the store out as a device, once it is found where it was, run
    /// `work` on it, and take the device away again.
    fn with_store<T>(state: &State, work: impl FnOnce(&Path) -> Result<T>) -> Result<T> {
        let store = state.store.as_ref().context("no store holds the boot sets")?;
        store.area.check_header()?;
        if dm::status(STORE_DEVICE)?.is_some() {
            dm::remove(STORE_DEVICE)?;
        }
        let node = store.area.map(STORE_DEVICE)?;
        let done = work(&node);
        let gone = dm::remove(STORE_DEVICE);
        let done = done?;
        gone?;
        Ok(done)
    }

    const METADATA: &str = "/metadata";

    /// Mount /metadata, where the state is kept, read-only where it is not
    /// mounted yet, as the recovery keeps it.
    pub fn metadata() -> Result<()> {
        let at = Path::new(METADATA);
        if !skyward_block::mount::is_mount_point(at)? {
            skyward_block::mount::mount_ro(&by_name().join("metadata"), at)?;
        }
        Ok(())
    }

    /// Run `work` with /metadata writable, and leave it read-only after.
    fn writable<T>(work: impl FnOnce() -> Result<T>) -> Result<T> {
        metadata()?;
        let at = Path::new(METADATA);
        skyward_block::mount::remount_writable(at, true)?;
        let done = work();
        let back = skyward_block::mount::remount_writable(at, false);
        let done = done?;
        back?;
        Ok(done)
    }

    /// The state as kept now.
    pub fn state() -> Result<State> {
        metadata()?;
        State::load(Path::new(PATH))
    }

    /// The program the other system starts with: this recovery's own.
    fn program() -> PathBuf {
        Path::new("/").join(skyward_config::ramdisk::SYSTEM_INIT)
    }

    /// Have the bootloader start `to`, writing its boot set into the boot
    /// partitions; see [`switch::switch`]. Switching to the other system
    /// waits for any update to be merged, and first checks that the other
    /// system's root is still where it was put.
    pub fn switch_to(next: Slot, to: Who) -> Result<()> {
        let state = state()?;
        if to == Who::Other {
            let update = skyward_vab::snapshot_state()?;
            ensure!(update == skyward_vab::SnapshotState::None, "an update is in flight ({update:?}), and the installed system has to start once more to merge it");
            state.system.as_ref().context("no other system is installed")?.root.check_header()?;
        }
        let (path, program) = (Path::new(PATH), program());
        writable(|| with_store(&state, |device| switch::switch(&Places { state: path, by_name: by_name(), store: device, program: &program }, next, to)))
    }

    /// Finish a switch cut off before, where one was; says whether there
    /// was one.
    pub fn resume() -> Result<bool> {
        let state = state()?;
        if state.switching.is_none() {
            return Ok(false);
        }
        let (path, program) = (Path::new(PATH), program());
        writable(|| with_store(&state, |device| switch::resume(&Places { state: path, by_name: by_name(), store: device, program: &program })))
    }

    /// What the boot partitions hold, set against the state as kept now;
    /// `starts` is the slot the bootloader starts.
    pub fn held(state: &State, starts: Slot) -> Result<Held> {
        switch::held(state, by_name(), starts)
    }

    /// Put the installed system's boot set back where the other system's
    /// is, as everything that writes or erases the installed system first
    /// does; says whether it had to. Where something else was written into
    /// those partitions since, nobody asked for it to be written over, and
    /// nothing is: the one who switches to the installed system on the
    /// systems page, told of it there, asks for that.
    pub fn ensure_installed() -> Result<bool> {
        resume()?;
        let state = state()?;
        let Some(slot) = state.occupied.as_deref().map(|s| Slot::from_suffix(s).with_context(|| format!("the other system is in slot {s:?}"))).transpose()? else {
            return Ok(false);
        };
        ensure!(
            held(&state, slot)? != Held::Rewritten,
            "the boot partitions of slot {} no longer hold the second system's boot set as Skyward wrote it, and the main system's is not written over what is there unasked: switch to the main system in Dual boot first",
            slot.suffix()
        );
        switch_to(slot, Who::Installed)?;
        Ok(true)
    }

    /// Whether the installed system's dtbo (and vendor_boot when the other
    /// system does not bring its own) in `slot` differ from when the other
    /// system was installed.
    pub fn changed(state: &State, slot: Slot) -> Result<bool> {
        changed_in(state, by_name(), slot)
    }

    /// Install the system in the package `zip`, whose contents are
    /// `contents`, with a root of `size` bytes: its root written into a
    /// new area of the data partition, which has to be open, and its boot
    /// set, with `program` to start it, put in the store, made where there
    /// is none yet. `slot` is the slot the phone runs from, whose
    /// init_boot image lends its header.
    pub fn install<R: Read + Seek>(zip: &mut ZipArchive<R>, contents: &Contents, size: u64, program: &[u8], slot: Slot, progress: &mut dyn FnMut(Step)) -> Result<()> {
        writable(|| install_now(zip, contents, size, program, slot, progress))
    }

    fn install_now<R: Read + Seek>(zip: &mut ZipArchive<R>, contents: &Contents, size: u64, program: &[u8], slot: Slot, progress: &mut dyn FnMut(Step)) -> Result<()> {
        let path = Path::new(PATH);
        let mut state = State::load(path)?;
        ensure!(state.switching.is_none(), "a switch begun before is not done yet");
        ensure!(state.system.is_none(), "another system is installed already");
        ensure!(size >= contents.least(), "a root of {size} bytes is less than the {} the system takes", contents.least());
        let room = room_now(slot)?;
        ensure!(size <= room, "the data partition has room for {room} bytes, less than {size}");
        let folder = Path::new(FOLDER);
        fs::create_dir_all(folder).with_context(|| format!("make {}", folder.display()))?;
        if state.store.is_none() {
            let boot = skyward_block::size_bytes(store::partition(by_name(), store::BOOT, slot))?;
            let init_boot = skyward_block::size_bytes(store::partition(by_name(), store::INIT_BOOT, slot))?;
            let vendor_boot = vendor_boot_size(slot)?;
            let area = area::create(&folder.join("store"), Store::size_for(boot, init_boot, vendor_boot), &mut |done, total| progress(Step::Allocating { done, total }))?;
            state.store = Some(Store { area, boot, init_boot, vendor_boot });
            state.save(path)?;
        }
        let store_ref = state.store.as_ref().expect("made above");
        ensure!(contents.boot <= store_ref.boot, "the boot image takes {} bytes, more than the {} of the boot partition", contents.boot, store_ref.boot);
        if let Some(vb_len) = contents.vendor_boot {
            ensure!(store_ref.vendor_boot > 0, "the store has no room for a vendor_boot image");
            ensure!(vb_len <= store_ref.vendor_boot, "the vendor_boot image takes {vb_len} bytes, more than the {} of the vendor_boot partition", store_ref.vendor_boot);
        }
        let id = contents.manifest.id.clone();
        let file = folder.join(format!("{id}.img"));
        let root = area::create(&file, size + HEADER, &mut |done, total| progress(Step::Allocating { done, total }))?;
        let made = (|| -> Result<System> {
            write_root(zip, &root, contents.root, progress)?;
            progress(Step::Finishing);
            let start = Start { id: id.clone(), filesystem: contents.manifest.filesystem.clone(), init: contents.manifest.init.clone(), root: root.clone() };
            let (init_boot, own_ramdisk, prop_source) = match contents.init_boot {
                true => {
                    let mut own = Vec::new();
                    zip.by_name(INIT_BOOT).context("open init_boot.img")?.read_to_end(&mut own).context("read init_boot.img")?;
                    let (image, own_ramdisk) = boot::with_start(&own, program, &start)?;
                    (image, Some(own_ramdisk), own)
                }
                false => {
                    let phone = fs::read(store::partition(by_name(), store::INIT_BOOT, slot)).context("read the phone's init_boot")?;
                    let image = boot::init_boot(&phone, program, &start)?;
                    (image, None, phone)
                }
            };
            let init_boot = crate::avb::init_boot_footed_preserving(&init_boot, &prop_source, state.store.as_ref().expect("made above").init_boot)?;
            let own_vendor_boot_bytes = match contents.vendor_boot {
                Some(vb_len) => {
                    let mut own = Vec::with_capacity(vb_len as usize);
                    zip.by_name(VENDOR_BOOT).context("open vendor_boot.img")?.read_to_end(&mut own).context("read vendor_boot.img")?;
                    ensure!(own.len() as u64 == vb_len, "vendor_boot.img read {} bytes, expected {vb_len}", own.len());
                    Some(own)
                }
                None => None,
            };
            let set = with_store(&state, |device| {
                let mut image = zip.by_name(BOOT).context("open boot.img")?;
                let store = state.store.as_ref().expect("made above");
                if let Some(ref vb_bytes) = own_vendor_boot_bytes {
                    let mut cursor = vb_bytes.as_slice();
                    store::put(store, device, OTHER, &mut image, contents.boot, &init_boot, Some((&mut cursor, vb_bytes.len() as u64)))
                } else if store.vendor_boot > 0 {
                    let mut stock_vb = File::open(store::partition(by_name(), store::VENDOR_BOOT, slot)).context("open the phone's vendor_boot")?;
                    skyward_block::drop_cache(&stock_vb)?;
                    store::put(store, device, OTHER, &mut image, contents.boot, &init_boot, Some((&mut stock_vb, store.vendor_boot)))
                } else {
                    store::put(store, device, OTHER, &mut image, contents.boot, &init_boot, None)
                }
            })?;
            let stock_vendor_boot = if state.store.as_ref().expect("made above").vendor_boot > 0 {
                sum_of(&store::partition(by_name(), store::VENDOR_BOOT, slot))?
            } else {
                String::new()
            };
            Ok(System {
                id: id.clone(),
                name: contents.manifest.name.clone(),
                version: contents.manifest.version.clone(),
                filesystem: contents.manifest.filesystem.clone(),
                init: contents.manifest.init.clone(),
                root: root.clone(),
                set,
                own_ramdisk,
                own_vendor_boot: contents.vendor_boot.is_some(),
                vendor_boot: stock_vendor_boot,
                dtbo: sum_of(&store::partition(by_name(), "dtbo", slot))?,
            })
        })();
        match made {
            Ok(system) => {
                state.system = Some(system);
                state.save(path)
            }
            Err(e) => match root.remove() {
                Ok(()) => Err(e),
                Err(r) => Err(e.context(format!("taking the root away afterwards failed too: {r:#}"))),
            },
        }
    }

    /// Write the root image from the package into the root area, after its
    /// header, then read it back.
    fn write_root<R: Read + Seek>(zip: &mut ZipArchive<R>, root: &Area, len: u64, progress: &mut dyn FnMut(Step)) -> Result<()> {
        ensure!(len <= root.size - HEADER, "the root image takes {len} bytes, more than its area's {}", root.size - HEADER);
        if dm::status(ROOT_DEVICE)?.is_some() {
            dm::remove(ROOT_DEVICE)?;
        }
        let node = root.map(ROOT_DEVICE)?;
        let written = (|| -> Result<()> {
            let mut out = OpenOptions::new().read(true).write(true).open(&node).with_context(|| format!("open {}", node.display()))?;
            let mut image = zip.by_name(ROOT).context("open rootfs.img")?;
            out.seek(SeekFrom::Start(HEADER))?;
            let mut buf = vec![0u8; CHUNK];
            let (mut sum, mut done) = (Sha256::new(), 0);
            while done < len {
                let n = (len - done).min(CHUNK as u64) as usize;
                image.read_exact(&mut buf[..n]).context("read rootfs.img")?;
                out.write_all(&buf[..n]).context("write the root")?;
                sum.update(&buf[..n]);
                done += n as u64;
                progress(Step::Writing { done, total: len * 2 });
            }
            out.sync_all().context("sync the root")?;
            skyward_block::drop_cache(&out)?;
            out.seek(SeekFrom::Start(HEADER))?;
            let (mut back, mut read) = (Sha256::new(), 0);
            while read < len {
                let n = (len - read).min(CHUNK as u64) as usize;
                out.read_exact(&mut buf[..n]).context("read the root back")?;
                back.update(&buf[..n]);
                read += n as u64;
                progress(Step::Writing { done: len + read, total: len * 2 });
            }
            ensure!(back.finalize() == sum.finalize(), "the root reads back different from what was written");
            Ok(())
        })();
        let gone = dm::remove(ROOT_DEVICE);
        written?;
        gone
    }

    /// Take the other system away: its boot set out of the partitions
    /// where it is there, its root and the store out of the data partition,
    /// which has to be open, and the state with them.
    pub fn remove() -> Result<()> {
        ensure!(skyward_block::mount::is_mount_point(data())?, "the data partition is not open");
        ensure_installed()?;
        writable(|| {
            let path = Path::new(PATH);
            let mut state = State::load(path)?;
            if let Some(system) = &state.system {
                system.root.remove()?;
                state.system = None;
                state.save(path)?;
            }
            if let Some(store) = &state.store {
                store.area.remove()?;
                state = State::default();
                state.save(path)?;
            }
            let folder = PathBuf::from(FOLDER);
            if folder.exists() && fs::read_dir(&folder)?.next().is_none() {
                fs::remove_dir(&folder).with_context(|| format!("delete {}", folder.display()))?;
            }
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_room_for_a_root_keeps_a_supers_worth_for_updates() {
        assert_eq!(room(59 * GB, 600 << 20, 9 * GB), 59 * GB - (600 << 20) - 9 * GB - HEADER);
        assert_eq!(room(GB, 0, 9 * GB), 0, "none to spare");
    }

    #[test]
    fn the_sizes_offered_start_at_what_the_root_takes_and_stay_within_room() {
        assert_eq!(sizes(3 << 30, 50 * GB), [4 * GB, 8 * GB, 16 * GB, 32 * GB], "3 GiB is past 3 GB");
        assert_eq!(sizes(100 << 20, 9 * GB), [GB, 8 * GB]);
        assert_eq!(sizes(20 * GB, 300 * GB), [20 * GB, 32 * GB, 64 * GB, 128 * GB, 256 * GB]);
        assert!(sizes(20 * GB, 10 * GB).is_empty(), "no room for it at all");
    }

    #[test]
    fn store_needed_accounts_for_three_partitions_until_created() {
        let mut state = State::default();
        assert_eq!(Store::needed(&state, 96 << 20, 8 << 20, 96 << 20), HEADER + (600 << 20));
        state.store = Some(Store {
            area: crate::state::tests::area("/data/skyward/systems/store", HEADER + (600 << 20)),
            boot: 96 << 20,
            init_boot: 8 << 20,
            vendor_boot: 96 << 20,
        });
        assert_eq!(Store::needed(&state, 96 << 20, 8 << 20, 96 << 20), 0);
    }

    #[test]
    fn changed_in_skips_vendor_boot_when_other_system_brings_its_own() {
        use crate::state::{Saved, System};
        let dir = tempfile::tempdir().unwrap();
        let vb_path = dir.path().join("vendor_boot_a");
        let dtbo_path = dir.path().join("dtbo_a");
        std::fs::write(&vb_path, vec![0x11; 4096]).unwrap();
        std::fs::write(&dtbo_path, vec![0x22; 4096]).unwrap();
        let vb_sum = sum_of(&vb_path).unwrap();
        let dtbo_sum = sum_of(&dtbo_path).unwrap();

        let make_state = |own_vendor_boot: bool| State {
            system: Some(System {
                id: "ubuntu".into(),
                name: "Ubuntu 26.04".into(),
                version: "26.04".into(),
                filesystem: "ext4".into(),
                init: "/sbin/init".into(),
                root: crate::state::tests::area("/data/skyward/systems/ubuntu.img", 1 << 20),
                set: Saved { entry: 2, boot: String::new(), init_boot: String::new(), vendor_boot: String::new() },
                own_ramdisk: Some(4096),
                own_vendor_boot,
                vendor_boot: vb_sum.clone(),
                dtbo: dtbo_sum.clone(),
            }),
            ..State::default()
        };

        let own = make_state(true);
        let shared = make_state(false);
        assert!(!changed_in(&own, dir.path(), Slot::A).unwrap());
        assert!(!changed_in(&shared, dir.path(), Slot::A).unwrap());

        // Changing vendor_boot warns only when the other system shares stock vendor_boot.
        std::fs::write(&vb_path, vec![0x33; 4096]).unwrap();
        assert!(!changed_in(&own, dir.path(), Slot::A).unwrap(), "own_vendor_boot ignores stock vendor_boot change");
        assert!(changed_in(&shared, dir.path(), Slot::A).unwrap(), "shared vendor_boot warns on change");

        // Changing dtbo always warns (both own_vendor_boot=true and false).
        std::fs::write(&vb_path, vec![0x11; 4096]).unwrap();
        std::fs::write(&dtbo_path, vec![0x44; 4096]).unwrap();
        assert!(changed_in(&own, dir.path(), Slot::A).unwrap(), "dtbo change still warns");
        assert!(changed_in(&shared, dir.path(), Slot::A).unwrap(), "dtbo change still warns");
    }
}
