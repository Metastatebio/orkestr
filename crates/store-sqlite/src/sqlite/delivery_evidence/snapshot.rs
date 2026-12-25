//! A stable SQLite view backed only by the runner's pinned evidence files.
use rustix::fs::{openat, Mode, OFlags, CWD};
use serde::Deserialize;
use std::{
    collections::{BTreeMap, HashMap},
    fs::{File, Metadata},
    io::{self, Read},
    os::{
        fd::AsRawFd,
        unix::fs::{FileExt, MetadataExt},
    },
    path::{Component, Path},
};

const ROOT: &str = "/areas/delivery-evidence";
const MOUNTS: &str = "/usr/libexec/orkestr-delivery-mounts.json";
const MAX_MOUNT_BYTES: u64 = 128 * 1024;
const MAX_WAL_BYTES: u64 = 64 * 1024 * 1024;

// SQLite's Unix main-file and WAL-index byte-range locks.
const PENDING: i64 = 0x4000_0000;
const WAL_WRITE: i64 = 120;
const WAL_CHECKPOINT: i64 = 121;
const WAL_READ_ONE: i64 = 124;
const WAL_DEADMAN: i64 = 128;
const WAL_FORMAT: u32 = 3_007_000;

#[derive(Clone, Copy, Deserialize, PartialEq)]
struct Identity(u64, u64);

impl From<&Metadata> for Identity {
    fn from(info: &Metadata) -> Self {
        Self(info.dev(), info.ino())
    }
}

fn open(path: &Path) -> io::Result<File> {
    // The runner's namespace restriction can refuse openat2. Walk pinned
    // directory descriptors with O_NOFOLLOW on every component.
    let parents = path
        .parent()
        .and_then(|parent| parent.strip_prefix("/").ok())
        .ok_or_else(scope)?;
    let dirs = OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let mut parent = openat(CWD, "/", dirs, Mode::empty())?;
    for component in parents.components() {
        let Component::Normal(name) = component else {
            return Err(scope());
        };
        parent = openat(&parent, name, dirs, Mode::empty())?;
    }
    let name = path.file_name().ok_or_else(scope)?;
    let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NONBLOCK | OFlags::NOFOLLOW;
    let fd = openat(&parent, name, flags, Mode::empty())?;
    let file = File::from(fd);
    if !file.metadata()?.is_file() {
        return Err(scope());
    }
    Ok(file)
}

fn scope() -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, "delivery evidence scope")
}

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid delivery snapshot")
}

fn mounted_file(path: &str, mounts: &BTreeMap<String, Identity>) -> io::Result<File> {
    let identity = mounts.get(path).ok_or_else(scope)?;
    let file = open(Path::new(path))?;
    if *identity != Identity::from(&file.metadata()?) {
        return Err(scope());
    }
    Ok(file)
}

fn lock(file: &File, offset: i64, len: i64, kind: libc::c_short) -> io::Result<()> {
    let range = libc::flock {
        l_type: kind,
        l_whence: libc::SEEK_SET as libc::c_short,
        l_start: offset as libc::off_t,
        l_len: len as libc::off_t,
        l_pid: 0,
    };
    // SAFETY: fd is an open read-only file and range is initialized. OFD locks
    // are released with their file description, independent of other readers.
    if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_OFD_SETLK, &range) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub(super) fn query_scope(path: &Path) -> io::Result<&str> {
    let path = path.to_str().ok_or_else(scope)?;
    let relative = path
        .strip_prefix(ROOT)
        .and_then(|part| part.strip_prefix('/'))
        .ok_or_else(scope)?;
    match relative {
        "adapter-evidence.sqlite3"
        | "v1.sqlite3"
        | "relay.sqlite3"
        | "timer-proofs.sqlite3"
        | "transport.sqlite3" => Ok(relative),
        _ if relative
            .strip_prefix("ledgers/")
            .and_then(|name| name.strip_suffix(".sqlite3"))
            .is_some_and(|id| {
                !id.is_empty()
                    && id.len() <= 128
                    && id
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
            }) =>
        {
            Ok("ledger")
        }
        _ => Err(scope()),
    }
}

pub(super) struct Snapshot {
    main: File,
    original: Metadata,
    wal: Option<Wal>,
    len: u64,
}

impl Snapshot {
    pub(super) fn open(path: &Path) -> io::Result<Self> {
        query_scope(path)?;
        let path = path.to_str().ok_or_else(scope)?;
        let manifest = open(Path::new(MOUNTS))?;
        let info = manifest.metadata()?;
        if info.uid() != 0 || info.mode() & 0o022 != 0 || info.len() > MAX_MOUNT_BYTES {
            return Err(scope());
        }
        let mounts: BTreeMap<String, Identity> =
            serde_json::from_reader(manifest.take(MAX_MOUNT_BYTES))?;
        let main = mounted_file(path, &mounts)?;
        lock(&main, PENDING, 1, libc::F_RDLCK as _)?;
        lock(&main, PENDING + 2, 510, libc::F_RDLCK as _)?;
        lock(&main, PENDING, 1, libc::F_UNLCK as _)?;
        let original = main.metadata()?;
        let wal_path = format!("{path}-wal");
        let shm_path = format!("{path}-shm");
        let wal = match (
            mounts.contains_key(&wal_path),
            mounts.contains_key(&shm_path),
        ) {
            (false, false) => None,
            (true, true) => Some(Wal::open(
                mounted_file(&wal_path, &mounts)?,
                mounted_file(&shm_path, &mounts)?,
            )?),
            _ => return Err(scope()),
        };
        let len = wal
            .as_ref()
            .and_then(|wal| wal.len)
            .unwrap_or(original.len());
        if len == 0 || len > i64::MAX as u64 {
            return Err(invalid());
        }
        Ok(Self {
            main,
            original,
            wal,
            len,
        })
    }

    pub(super) fn len(&self) -> u64 {
        self.len
    }

    pub(super) fn unchanged(&self) -> io::Result<()> {
        let now = self.main.metadata()?;
        let stamp = |info: &Metadata| {
            (
                info.len(),
                info.mtime(),
                info.mtime_nsec(),
                info.ctime(),
                info.ctime_nsec(),
            )
        };
        if stamp(&self.original) != stamp(&now) {
            return Err(invalid());
        }
        Ok(())
    }

    pub(super) fn read(&self, mut offset: u64, mut output: &mut [u8]) -> io::Result<()> {
        let Some(wal) = self.wal.as_ref().filter(|wal| wal.len.is_some()) else {
            return self.main.read_exact_at(output, offset);
        };
        while !output.is_empty() {
            let page = offset / wal.page_size + 1;
            let position = offset % wal.page_size;
            let chunk = output.len().min((wal.page_size - position) as usize);
            if let Some(frame) = wal.frames.get(&(page as u32)) {
                wal.file
                    .read_exact_at(&mut output[..chunk], frame + position)?;
            } else {
                self.main.read_exact_at(&mut output[..chunk], offset)?;
            }
            offset += chunk as u64;
            output = &mut output[chunk..];
        }
        Ok(())
    }
}

struct Wal {
    file: File,
    _shm: File,
    page_size: u64,
    len: Option<u64>,
    frames: HashMap<u32, u64>,
}

impl Wal {
    fn open(file: File, shm: File) -> io::Result<Self> {
        lock(&shm, WAL_DEADMAN, 1, libc::F_RDLCK as _)?;
        lock(&shm, WAL_CHECKPOINT, 1, libc::F_RDLCK as _)?;
        lock(&shm, WAL_WRITE, 1, libc::F_RDLCK as _)?;
        // Pin this WAL generation while writers append. The checkpoint lock
        // keeps the main-file pages belonging to this view from changing.
        lock(&shm, WAL_READ_ONE, 1, libc::F_RDLCK as _)?;
        let mut index = [0; 96];
        shm.read_exact_at(&mut index, 0)?;
        let native = |at| u32::from_ne_bytes(index[at..at + 4].try_into().unwrap());
        if index[..48] != index[48..] || native(0) != WAL_FORMAT || index[12] != 1 {
            return Err(invalid());
        }
        let committed = u64::from(native(16));
        let pages = native(20);
        let mut result = Self {
            file,
            _shm: shm,
            page_size: 0,
            len: None,
            frames: HashMap::new(),
        };
        // SQLite publishes the index header after a commit. Appends after the
        // write lock drops cannot change this prefix while our read lock holds.
        lock(&result._shm, WAL_WRITE, 1, libc::F_UNLCK as _)?;
        if committed != 0 {
            result.index_frames(committed, pages, &index[..48])?;
        }
        Ok(result)
    }

    fn index_frames(&mut self, committed: u64, pages: u32, index: &[u8]) -> io::Result<()> {
        let mut header = [0; 32];
        self.file.read_exact_at(&mut header, 0)?;
        let be32 = |bytes: &[u8]| u32::from_be_bytes(bytes.try_into().unwrap());
        let index_page = u16::from_ne_bytes(index[14..16].try_into().unwrap());
        let page_size = be32(&header[8..12]);
        if !matches!(be32(&header[..4]), 0x377f_0682 | 0x377f_0683)
            || be32(&header[4..8]) != WAL_FORMAT
            || !(512..=65_536).contains(&page_size)
            || !page_size.is_power_of_two()
            || page_size
                != if index_page == 1 {
                    65_536
                } else {
                    u32::from(index_page)
                }
            || header[16..24] != index[32..40]
            || pages == 0
        {
            return Err(invalid());
        }
        self.page_size = u64::from(page_size);
        let frame_size = 24 + self.page_size;
        let end = 32 + committed * frame_size;
        if end > MAX_WAL_BYTES || end > self.file.metadata()?.len() {
            return Err(invalid());
        }
        let mut frame = [0; 24];
        for offset in (32..end).step_by(frame_size as usize) {
            self.file.read_exact_at(&mut frame, offset)?;
            let page = be32(&frame[..4]);
            if page == 0 || frame[8..16] != header[16..24] {
                return Err(invalid());
            }
            if page <= pages {
                self.frames.insert(page, offset + 24);
            }
        }
        // Verify the commit marker and checksum SQLite recorded in the index.
        if be32(&frame[4..8]) != pages
            || (0..2).any(|word| {
                let at = word * 4;
                be32(&frame[16 + at..20 + at])
                    != u32::from_ne_bytes(index[24 + at..28 + at].try_into().unwrap())
            })
        {
            return Err(invalid());
        }
        self.len = Some(u64::from(pages) * self.page_size);
        Ok(())
    }
}
