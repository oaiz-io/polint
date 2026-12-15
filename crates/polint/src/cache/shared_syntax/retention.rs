use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::Path;
use std::sync::atomic::Ordering;
use std::time::{Duration, SystemTime};

use crate::repo_fs::VerifiedDir;
use crate::subprocess::embedded_cache::verify_private_dir_metadata;

use super::{Location, SharedSyntax, TOUCH_INTERVAL};
use crate::cache::SharedSyntaxStatus;

const DAY: Duration = Duration::from_secs(86_400);
const MAX_IDLE: Duration = Duration::from_secs(14 * DAY.as_secs() + TOUCH_INTERVAL.as_secs());
const JOURNAL_LIMIT: u64 = 32 * 1024;
const CATEGORIES: [&str; 2] = ["analysis", "layers"];

pub(super) fn charge(bytes: u64) -> u64 {
    bytes.max(1).div_ceil(4096).saturating_mul(4096)
}

pub(super) fn encode_header(seconds: u64, total_bytes: u64) -> [u8; 16] {
    let mut header = [0_u8; 16];
    header[..8].copy_from_slice(&seconds.to_le_bytes());
    header[8..].copy_from_slice(&total_bytes.to_le_bytes());
    header
}

fn is_id(name: &str) -> bool {
    name.len() == 64 && name.bytes().all(|byte| byte.is_ascii_hexdigit())
}

struct Entry {
    dir_index: usize,
    name: String,
    sort_key: String,
    modified: SystemTime,
    bytes: u64,
    temporary: bool,
    layer: bool,
}

struct FamilyDirs {
    id: String,
    dir: VerifiedDir,
}

struct CategoryDir {
    dir: VerifiedDir,
    family_index: usize,
    category: &'static str,
}

fn same_dir_identity(path: &Path, dir: &VerifiedDir) -> bool {
    let Ok(fd_meta) = dir.metadata() else {
        return false;
    };
    if verify_private_dir_metadata(path, &fd_meta).is_err() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let Ok(path_meta) = fs::symlink_metadata(path) else {
            return false;
        };
        fd_meta.dev() == path_meta.dev() && fd_meta.ino() == path_meta.ino()
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn visit(
    root: &Path,
    root_dir: &VerifiedDir,
    mut on_entry: impl FnMut(&str, usize, &VerifiedDir, Entry),
) -> io::Result<(Vec<FamilyDirs>, Vec<CategoryDir>)> {
    let mut families = Vec::new();
    let mut category_dirs = Vec::new();
    let root_entries = match fs::read_dir(root) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok((families, category_dirs));
        }
        entries => entries?,
    };
    for family in root_entries {
        let family = match family {
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            family => family?,
        };
        let name = family.file_name();
        let Some(id) = name.to_str().filter(|name| is_id(name)) else {
            continue;
        };
        let file_type = match family.file_type() {
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            file_type => file_type?,
        };
        if !file_type.is_dir() {
            continue;
        }
        let family_path = root.join(id);
        let Ok(Some(family_dir)) = root_dir.open_child_dir(id) else {
            continue;
        };
        if !same_dir_identity(&family_path, &family_dir) {
            continue;
        }
        let family_index = families.len();
        for category in CATEGORIES {
            let dir_path = family_path.join(category);
            let Ok(Some(category_dir)) = family_dir.open_child_dir(category) else {
                continue;
            };
            if !same_dir_identity(&dir_path, &category_dir) {
                continue;
            }
            let records = match fs::read_dir(&dir_path) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                records => records?,
            };
            let dir_index = category_dirs.len();
            for record in records {
                let record = match record {
                    Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                    record => record?,
                };
                let name = record.file_name();
                let Some(name) = name.to_str() else { continue };
                let temporary = name.strip_prefix(".polint-btmp-").is_some_and(|suffix| {
                    suffix.split_once('-').is_some_and(|(pid, seq)| {
                        pid.parse::<u32>().is_ok() && seq.parse::<u64>().is_ok()
                    })
                });
                if !temporary && !name.strip_suffix(".bin").is_some_and(is_id) {
                    continue;
                }
                let metadata = match record.metadata() {
                    Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                    metadata => metadata?,
                };
                if metadata.is_file() {
                    let sort_key = format!("{id}/{category}/{name}");
                    on_entry(
                        id,
                        dir_index,
                        &category_dir,
                        Entry {
                            dir_index,
                            name: name.to_owned(),
                            sort_key,
                            modified: metadata.modified()?,
                            bytes: charge(metadata.len()),
                            temporary,
                            layer: category == "layers",
                        },
                    );
                }
            }
            category_dirs.push(CategoryDir {
                dir: category_dir,
                family_index,
                category,
            });
        }
        families.push(FamilyDirs {
            id: id.to_owned(),
            dir: family_dir,
        });
    }
    Ok((families, category_dirs))
}

pub(in crate::cache) fn status(repo: &Path) -> Option<SharedSyntaxStatus> {
    let location = Location::resolve(repo)?;
    let mut status = SharedSyntaxStatus {
        root: location.root.display().to_string(),
        family_path: location.root.join(&location.family).display().to_string(),
        budget_bytes: location.budget,
        charged_bytes: 0,
        family_bytes: 0,
        family_files: 0,
    };
    if let Some(root_dir) = VerifiedDir::open_existing(&location.root, None).ok()? {
        if !same_dir_identity(&location.root, &root_dir) {
            return None;
        }
        visit(&location.root, &root_dir, |id, _, _, entry| {
            status.charged_bytes = status.charged_bytes.saturating_add(entry.bytes);
            if id == location.family {
                status.family_bytes = status.family_bytes.saturating_add(entry.bytes);
                status.family_files += 1;
            }
        })
        .ok()?;
    }
    Some(status)
}

fn sweep(root: &Path, root_dir: &VerifiedDir, budget: u64, now: SystemTime) -> io::Result<u64> {
    if !same_dir_identity(root, root_dir) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "shared syntax root failed private directory check",
        ));
    }
    let mut total = 0_u64;
    let mut candidates = Vec::new();
    let (families, category_dirs) = visit(root, root_dir, |_, _, dir, entry| {
        let age = now.duration_since(entry.modified).unwrap_or_default();
        if (entry.temporary || age > MAX_IDLE) && dir.remove_file_checked(&entry.name) {
            return;
        }
        total = total.saturating_add(entry.bytes);
        candidates.push(entry);
    })?;
    if total > budget {
        candidates.sort_unstable_by(|left, right| {
            right
                .layer
                .cmp(&left.layer)
                .then_with(|| left.modified.cmp(&right.modified))
                .then_with(|| left.sort_key.cmp(&right.sort_key))
        });
        let target = budget / 5 * 4;
        for entry in candidates {
            if total <= target {
                break;
            }
            if category_dirs[entry.dir_index]
                .dir
                .remove_file_checked(&entry.name)
            {
                total = total.saturating_sub(entry.bytes);
            }
        }
    }
    for category_dir in category_dirs {
        let family_index = category_dir.family_index;
        let category = category_dir.category;
        drop(category_dir);
        let _ = families[family_index].dir.remove_empty_dir(category);
    }
    for family in families {
        let id = family.id;
        drop(family.dir);
        let _ = root_dir.remove_empty_dir(&id);
    }
    Ok(total)
}

fn due(gate: &mut File, now: u64, budget: u64) -> io::Result<bool> {
    let mut bytes = Vec::new();
    gate.take(JOURNAL_LIMIT + 1).read_to_end(&mut bytes)?;
    if bytes.len() < 16 || bytes.len() as u64 > JOURNAL_LIMIT || !bytes.len().is_multiple_of(8) {
        return Ok(true);
    }
    let mut values = bytes
        .as_chunks::<8>()
        .0
        .iter()
        .copied()
        .map(u64::from_le_bytes);
    let last = values.next().unwrap_or_default();
    Ok(last > now || now - last >= DAY.as_secs() || values.fold(0, u64::saturating_add) > budget)
}

pub(super) fn bootstrap_empty_gate(
    location: &Location,
    root_dir: &VerifiedDir,
    mut gate: File,
) -> Option<()> {
    if gate.metadata().ok()?.len() != 0 {
        return Some(());
    }
    if gate.try_lock().is_err() {
        return Some(());
    }
    let metadata = gate.metadata().ok()?;
    if metadata.len() != 0 {
        return Some(());
    }
    super::verify_gate_metadata(&location.root.join("gate"), &metadata)?;
    if !same_dir_identity(&location.root, root_dir) || !root_dir.child_file_matches("gate", &gate) {
        return None;
    }
    if !root_dir.contains_only_entry("gate") {
        return Some(());
    }
    let Some(seconds) = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .ok()
        .map(|elapsed| elapsed.as_secs())
    else {
        return Some(());
    };
    let header = encode_header(seconds, 0);
    let _ = gate.write_all(&header);
    Some(())
}

impl SharedSyntax {
    pub(super) fn maintain(&self) -> Option<()> {
        let mut gate = self.gate()?;
        gate.try_lock_shared().ok()?;
        let growth = self.written.swap(0, Ordering::Relaxed);
        if growth != 0 && (16..=JOURNAL_LIMIT).contains(&gate.metadata().ok()?.len()) {
            gate.write_all(&growth.to_le_bytes()).ok()?;
            std::io::Seek::rewind(&mut gate).ok()?;
        }
        let now = SystemTime::now();
        let seconds = now.duration_since(SystemTime::UNIX_EPOCH).ok()?.as_secs();
        if !due(&mut gate, seconds, self.location.budget).ok()? {
            return Some(());
        }
        gate.unlock().ok()?;
        gate.try_lock().ok()?;
        std::io::Seek::rewind(&mut gate).ok()?;
        let now = SystemTime::now();
        let seconds = now.duration_since(SystemTime::UNIX_EPOCH).ok()?.as_secs();
        if due(&mut gate, seconds, self.location.budget).ok()? {
            let total = sweep(
                &self.location.root,
                &self.root_dir,
                self.location.budget,
                now,
            )
            .ok()?;
            let header = encode_header(seconds, total);
            gate.set_len(0).ok()?;
            gate.write_all(&header).ok()?;
        }
        Some(())
    }
}

impl Drop for SharedSyntax {
    fn drop(&mut self) {
        self.maintain();
    }
}
