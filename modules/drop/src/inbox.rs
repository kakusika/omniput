//! Files that have arrived and wait to be dragged to where they belong.
//!
//! Nothing here is a place to keep files: a file leaves when it is dragged out or
//! discarded. Until then it survives a restart.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use directories::{BaseDirs, UserDirs};
use serde::{Deserialize, Serialize};

use crate::protocol::new_file_id;
use crate::storage::sanitize_file_name;

/// How long a file stays on disk after it was dragged out. The program it was
/// dropped on may read it only later, as a browser does for an upload.
const KEEP_TAKEN: Duration = Duration::from_secs(24 * 60 * 60);

const ENTRY: &str = "entry.json";
const TAKEN: &str = "taken";
const CONTENT: &str = "content";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InboxFile {
    /// Sorts by time of arrival.
    pub id: String,
    pub peer_name: String,
    pub peer_fingerprint: String,
    pub file_name: String,
    pub size: u64,
    pub path: PathBuf,
}

/// What is known about a file besides its content. Written last, so a folder
/// without it is a file that did not arrive completely.
#[derive(Debug, Serialize, Deserialize)]
struct Entry {
    peer_name: String,
    peer_fingerprint: String,
    file_name: String,
}

pub struct Inbox {
    dir: PathBuf,
}

impl Inbox {
    pub fn open() -> Self {
        let cache =
            BaseDirs::new().map_or_else(std::env::temp_dir, |d| d.cache_dir().to_path_buf());
        Self::at(cache.join("omniput").join("drop"))
    }

    fn at(dir: PathBuf) -> Self {
        Self { dir }
    }

    pub fn store(
        &self,
        peer_name: &str,
        peer_fingerprint: &str,
        raw_name: &str,
        data: &[u8],
    ) -> io::Result<InboxFile> {
        create_private_dir(&self.dir)?;
        let id = format!("{:020}", new_file_id());
        let folder = self.dir.join(&id);
        let result = write_entry(&folder, peer_name, peer_fingerprint, raw_name, data);
        if result.is_err() {
            let _ = fs::remove_dir_all(&folder);
        }
        result?;
        read_entry(&folder, id).ok_or_else(|| io::Error::other("the file did not stay on disk"))
    }

    /// The waiting files, newest first. Removes what nobody needs any more.
    pub fn load(&self, now: SystemTime) -> Vec<InboxFile> {
        let Ok(folders) = fs::read_dir(&self.dir) else {
            return Vec::new();
        };
        let mut files = Vec::new();
        for folder in folders.flatten().map(|f| f.path()) {
            let id = folder.file_name().and_then(|n| n.to_str());
            let taken = fs::metadata(folder.join(TAKEN)).and_then(|m| m.modified());
            if let Ok(taken) = taken {
                if now.duration_since(taken).is_ok_and(|age| age >= KEEP_TAKEN) {
                    let _ = fs::remove_dir_all(&folder);
                }
            } else if let Some(file) = id.and_then(|id| read_entry(&folder, id.to_string())) {
                files.push(file);
            } else {
                let _ = fs::remove_dir_all(&folder);
            }
        }
        files.sort_by(|a, b| b.id.cmp(&a.id));
        files
    }

    /// The file was dragged out: it is no longer waiting.
    pub fn take(&self, id: &str) {
        let _ = fs::write(self.dir.join(id).join(TAKEN), b"");
    }

    /// Moves a waiting file to the download folder the user has set up. Without
    /// one, the home folder takes it, as the XDG user directories prescribe.
    pub fn save(&self, file: &InboxFile) -> io::Result<()> {
        let dirs = UserDirs::new().ok_or_else(|| io::Error::other("no home folder"))?;
        let folder = dirs.download_dir().unwrap_or_else(|| dirs.home_dir());
        self.save_to(file, folder)
    }

    fn save_to(&self, file: &InboxFile, folder: &Path) -> io::Result<()> {
        fs::create_dir_all(folder)?;
        let data = fs::read(&file.path)?;
        let (path, mut target) = create_unique(folder, &file.file_name)?;
        let written = target.write_all(&data).and_then(|()| target.sync_all());
        if written.is_err() {
            let _ = fs::remove_file(path);
        }
        written?;
        self.discard(&file.id);
        Ok(())
    }

    pub fn discard(&self, id: &str) {
        let _ = fs::remove_dir_all(self.dir.join(id));
    }
}

/// Creates `name` in `folder`, or `name (1)` and so on: never replaces a file.
fn create_unique(folder: &Path, name: &str) -> io::Result<(PathBuf, fs::File)> {
    let path = Path::new(name);
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or(name);
    let extension = path.extension().and_then(|e| e.to_str());
    let mut candidate = name.to_string();
    for n in 1.. {
        let path = folder.join(&candidate);
        match fs::File::create_new(&path) {
            Ok(file) => return Ok((path, file)),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                candidate = match extension {
                    Some(extension) => format!("{stem} ({n}).{extension}"),
                    None => format!("{stem} ({n})"),
                };
            }
            Err(err) => return Err(err),
        }
    }
    unreachable!("the loop has no end")
}

fn create_private_dir(dir: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(dir)
}

fn write_entry(
    folder: &Path,
    peer_name: &str,
    peer_fingerprint: &str,
    raw_name: &str,
    data: &[u8],
) -> io::Result<()> {
    let content = folder.join(CONTENT);
    fs::create_dir_all(&content)?;
    let file_name = sanitize_file_name(raw_name);
    fs::write(content.join(&file_name), data)?;
    let entry = Entry {
        peer_name: peer_name.to_string(),
        peer_fingerprint: peer_fingerprint.to_string(),
        file_name,
    };
    fs::write(folder.join(ENTRY), serde_json::to_vec(&entry)?)
}

fn read_entry(folder: &Path, id: String) -> Option<InboxFile> {
    let entry: Entry = serde_json::from_slice(&fs::read(folder.join(ENTRY)).ok()?).ok()?;
    let path = folder.join(CONTENT).join(&entry.file_name);
    let size = fs::metadata(&path).ok()?.len();
    Some(InboxFile {
        id,
        peer_name: entry.peer_name,
        peer_fingerprint: entry.peer_fingerprint,
        file_name: entry.file_name,
        size,
        path,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn files_wait_until_they_are_taken_or_discarded() {
        let dir = std::env::temp_dir().join(format!("omniput-drop-inbox-{}", new_file_id()));
        let inbox = Inbox::at(dir.clone());
        let now = SystemTime::now();
        assert!(inbox.load(now).is_empty());

        // Same name twice: both keep it.
        let a = inbox.store("win", "fp", "ref.png", b"one").unwrap();
        let b = inbox.store("win", "fp", "../ref.png", b"three").unwrap();
        assert_eq!(b.path.file_name().unwrap(), "ref.png");
        assert_eq!((b.size, fs::read(&a.path).unwrap()), (5, b"one".to_vec()));
        // A restart finds them again, newest first.
        assert_eq!(Inbox::at(dir.clone()).load(now), [b.clone(), a.clone()]);

        // Taken: gone from the list at once, from the disk a day later.
        inbox.take(&a.id);
        assert_eq!(inbox.load(now), std::slice::from_ref(&b));
        assert!(a.path.exists());
        assert_eq!(inbox.load(now + KEEP_TAKEN * 2), std::slice::from_ref(&b));
        assert!(!a.path.exists());

        // Saved: it leaves, and replaces nothing.
        let folder = dir.join("downloads");
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join("ref.png"), b"mine").unwrap();
        let c = inbox.store("win", "fp", "ref.png", b"four").unwrap();
        inbox.save_to(&c, &folder).unwrap();
        assert_eq!(fs::read(folder.join("ref.png")).unwrap(), b"mine");
        assert_eq!(fs::read(folder.join("ref (1).png")).unwrap(), b"four");
        assert!(!c.path.exists());
        // If that fails, it stays.
        assert!(inbox.save_to(&b, &folder.join("ref.png")).is_err());
        assert!(b.path.exists());
        fs::remove_dir_all(&folder).unwrap();

        // Half a file is no file.
        fs::create_dir_all(dir.join("5").join(CONTENT)).unwrap();
        assert_eq!(inbox.load(now).len(), 1);
        assert!(!dir.join("5").exists());

        inbox.discard(&b.id);
        assert!(inbox.load(now).is_empty() && !b.path.exists());
        let _ = fs::remove_dir_all(&dir);
    }
}
