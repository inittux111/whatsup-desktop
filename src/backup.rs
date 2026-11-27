//! Keeps copies of each account's WebKit data from before WhatsApp Web
//! loads, so a sign-out that WhatsApp decides on at startup (while the phone
//! still lists the device) can be undone by putting a copy back.
//!
//! A copy is taken at the first start after each boot, the start where those
//! sign-outs happen, and the newest `KEEP` are kept. Copies are btrfs/XFS
//! reflinks: instant, and they only take space as the live data changes. On a
//! filesystem without reflinks no copy is made, so startup never waits for a
//! full copy.

use std::fs;
use std::io;
use std::path::Path;
use std::process::Command;

use gtk::{gio, glib};

use crate::paths;

/// How many copies to keep, one per boot.
const KEEP: usize = 3;
/// The file in each copy that names the boot it was taken in.
const BOOT_FILE: &str = "boot_id";
/// The folder in each copy holding the account's data.
const DATA_DIR: &str = "data";

/// Copies `account`'s data folder `data` in the background, unless this boot
/// already has a copy, then calls `done` on the main thread. `done` also runs
/// when there's nothing to copy or the copy fails.
pub fn before_load(account: &str, data: &Path, done: impl FnOnce() + 'static) {
    let Some(backups) = paths::account_backups(account) else {
        done();
        return;
    };
    let data = data.to_path_buf();
    glib::spawn_future_local(async move {
        let result = gio::spawn_blocking(move || take(&data, &backups, &current_boot()?)).await;
        match result {
            Ok(Ok(true)) => glib::g_message!("whatsup-desktop", "backed up an account's data"),
            Ok(Ok(false)) => {}
            Ok(Err(err)) => {
                glib::g_message!("whatsup-desktop", "no backup of an account's data: {err}")
            }
            Err(_) => glib::g_warning!("whatsup-desktop", "the backup thread panicked"),
        }
        done();
    });
}

/// The kernel's id for the current boot.
fn current_boot() -> io::Result<String> {
    Ok(fs::read_to_string("/proc/sys/kernel/random/boot_id")?
        .trim()
        .to_owned())
}

/// Copies `data` into a new folder in `backups` unless the newest copy there
/// is from `boot`, then removes all but the newest `KEEP`. Returns whether it
/// made a copy.
fn take(data: &Path, backups: &Path, boot: &str) -> io::Result<bool> {
    if !data.is_dir() {
        return Ok(false);
    }
    paths::ensure_private(backups)?;
    let copies = copies(backups)?;
    if let Some(newest) = copies.last()
        && fs::read_to_string(backups.join(newest).join(BOOT_FILE))
            .ok()
            .as_deref()
            == Some(boot)
    {
        return Ok(false);
    }

    let name = next_name(&copies);
    let partial = backups.join(format!(".{name}"));
    let made =
        copy_into(data, &partial, boot).and_then(|()| fs::rename(&partial, backups.join(&name)));
    if let Err(err) = made {
        let _ = fs::remove_dir_all(&partial);
        return Err(err);
    }

    let mut copies = copies;
    copies.push(name);
    for old in outdated(&copies) {
        fs::remove_dir_all(backups.join(old))?;
    }
    Ok(true)
}

/// Fills the new folder `partial` with a reflink copy of `data` and the boot id.
fn copy_into(data: &Path, partial: &Path, boot: &str) -> io::Result<()> {
    paths::ensure_private(partial)?;
    let status = Command::new("cp")
        .args(["-a", "--reflink=always", "--"])
        .arg(data)
        .arg(partial.join(DATA_DIR))
        .stderr(std::process::Stdio::null())
        .status()?;
    if !status.success() {
        return Err(io::Error::other("the filesystem can't make instant copies"));
    }
    fs::write(partial.join(BOOT_FILE), boot)
}

/// The finished copies in `backups`, oldest first. Unfinished ones start with
/// a dot and are left out.
fn copies(backups: &Path) -> io::Result<Vec<String>> {
    let mut names: Vec<String> = fs::read_dir(backups)?
        .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
        .filter(|name| is_copy_name(name))
        .collect();
    names.sort();
    Ok(names)
}

/// Copies are numbered with zero-padded digits, so they sort oldest first.
fn is_copy_name(name: &str) -> bool {
    name.len() == 6 && name.bytes().all(|b| b.is_ascii_digit())
}

/// The name for a copy newer than all of `copies` (sorted).
fn next_name(copies: &[String]) -> String {
    let last = copies
        .last()
        .and_then(|n| n.parse::<u32>().ok())
        .unwrap_or(0);
    format!("{:06}", (last + 1) % 1_000_000)
}

/// The copies to remove so only the newest `KEEP` of `copies` (sorted) stay.
fn outdated(copies: &[String]) -> &[String] {
    &copies[..copies.len().saturating_sub(KEEP)]
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn numbers_copies_in_order() {
        assert_eq!(next_name(&[]), "000001");
        assert_eq!(next_name(&names(&["000001", "000009"])), "000010");
    }

    #[test]
    fn keeps_the_newest_copies() {
        let copies = names(&["000001", "000002", "000003", "000004"]);
        assert_eq!(outdated(&copies), &names(&["000001"])[..]);
        assert!(outdated(&copies[..2]).is_empty());
    }

    #[test]
    fn ignores_unfinished_and_foreign_entries() {
        assert!(is_copy_name("000042"));
        assert!(!is_copy_name(".000042"));
        assert!(!is_copy_name("boot_id"));
        assert!(!is_copy_name("../../x"));
    }

    fn temp(name: &str) -> PathBuf {
        // In the target folder rather than /tmp: it's on the same filesystem
        // as the source tree, which is where reflinks are likely to work.
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join(format!("backup-test-{name}-{}", std::process::id()))
    }

    #[test]
    fn copies_once_per_boot_and_keeps_three() {
        let root = temp("rotate");
        let data = root.join("data");
        let backups = root.join("backups");
        fs::create_dir_all(data.join("storage")).unwrap();
        fs::write(data.join("storage/db"), "contents").unwrap();

        let first = match take(&data, &backups, "boot-a") {
            Ok(made) => made,
            Err(_) => {
                // No reflinks here: nothing may be left behind.
                assert!(copies(&backups).unwrap().is_empty());
                assert_eq!(fs::read_dir(&backups).unwrap().count(), 0);
                fs::remove_dir_all(root).unwrap();
                return;
            }
        };
        assert!(first);
        assert!(!take(&data, &backups, "boot-a").unwrap());
        for boot in ["boot-b", "boot-c", "boot-d"] {
            assert!(take(&data, &backups, boot).unwrap());
        }
        let kept = copies(&backups).unwrap();
        assert_eq!(kept, names(&["000002", "000003", "000004"]));
        let newest = backups.join("000004");
        assert_eq!(
            fs::read_to_string(newest.join(BOOT_FILE)).unwrap(),
            "boot-d"
        );
        assert_eq!(
            fs::read_to_string(newest.join("data/storage/db")).unwrap(),
            "contents"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn copies_nothing_without_data() {
        let root = temp("empty");
        assert!(!take(&root.join("missing"), &root.join("backups"), "boot").unwrap());
        assert!(!root.exists());
    }
}
