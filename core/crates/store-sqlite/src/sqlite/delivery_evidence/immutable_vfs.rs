//! Present a pinned view to the pager without exposing any filesystem opens.
use super::snapshot::Snapshot;
use libsqlite3_sys::*;
use std::{
    ffi::{c_char, c_int, c_void, CStr},
    io,
    mem::size_of,
    ptr, slice,
    sync::{Arc, Mutex, MutexGuard, OnceLock},
};

pub(super) const NAME: &str = "delivery-evidence";
pub(super) const FILE: &str = "/delivery-snapshot";
static PENDING: Mutex<Option<Arc<Snapshot>>> = Mutex::new(None);
static OPENING: Mutex<()> = Mutex::new(());
static REGISTERED: OnceLock<c_int> = OnceLock::new();

pub(super) struct Registration {
    _opening: MutexGuard<'static, ()>,
}

impl Registration {
    pub(super) fn prepare(snapshot: Arc<Snapshot>) -> io::Result<Self> {
        let code = REGISTERED.get_or_init(register);
        if *code != SQLITE_OK {
            return Err(io::Error::other("delivery snapshot VFS registration"));
        }
        let opening = OPENING
            .try_lock()
            .map_err(|_| io::Error::other("delivery snapshot already pending"))?;
        let mut pending = PENDING
            .lock()
            .map_err(|_| io::Error::other("delivery snapshot VFS unavailable"))?;
        *pending = Some(snapshot);
        Ok(Self { _opening: opening })
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        if let Ok(mut pending) = PENDING.lock() {
            pending.take();
        }
    }
}

fn register() -> c_int {
    // SAFETY: SQLite initializes and owns its default VFS. Copy its standard
    // time and randomness callbacks, and give the registered copy static storage.
    unsafe {
        let base = sqlite3_vfs_find(ptr::null());
        if base.is_null() {
            return SQLITE_CANTOPEN;
        }
        let vfs = Box::new(sqlite3_vfs {
            iVersion: 1,
            szOsFile: size_of::<SnapshotFile>() as c_int,
            pNext: ptr::null_mut(),
            pAppData: ptr::null_mut(),
            zName: c"delivery-evidence".as_ptr(),
            xOpen: Some(open),
            xDelete: Some(delete),
            xAccess: Some(access),
            xFullPathname: Some(full_path),
            xDlOpen: None,
            xDlError: None,
            xDlSym: None,
            xDlClose: None,
            ..*base
        });
        sqlite3_vfs_register(Box::leak(vfs), 0)
    }
}

#[repr(C)]
struct SnapshotFile {
    file: sqlite3_file,
    snapshot: Arc<Snapshot>,
}

// SAFETY: The method table is immutable and all of its pointers are functions.
struct Methods(sqlite3_io_methods);
unsafe impl Sync for Methods {}

static METHODS: Methods = Methods(sqlite3_io_methods {
    iVersion: 1,
    xClose: Some(close),
    xRead: Some(read),
    xWrite: Some(write),
    xTruncate: Some(truncate),
    xSync: Some(readonly),
    xFileSize: Some(file_size),
    xLock: Some(no_lock),
    xUnlock: Some(no_lock),
    xCheckReservedLock: Some(no_reserved_lock),
    xFileControl: Some(file_control),
    xSectorSize: Some(sector_size),
    xDeviceCharacteristics: Some(characteristics),
    xShmMap: None,
    xShmLock: None,
    xShmBarrier: None,
    xShmUnmap: None,
    xFetch: None,
    xUnfetch: None,
});

unsafe extern "C" fn open(
    _: *mut sqlite3_vfs,
    path: sqlite3_filename,
    file: *mut sqlite3_file,
    flags: c_int,
    actual: *mut c_int,
) -> c_int {
    // SAFETY: SQLite provides szOsFile bytes for file, a NUL-terminated
    // filename when present, and an optional flags output pointer.
    unsafe {
        (*file).pMethods = ptr::null();
        if path.is_null()
            || CStr::from_ptr(path).to_bytes() != FILE.as_bytes()
            || flags & (SQLITE_OPEN_MAIN_DB | SQLITE_OPEN_READONLY)
                != SQLITE_OPEN_MAIN_DB | SQLITE_OPEN_READONLY
            || flags & (SQLITE_OPEN_CREATE | SQLITE_OPEN_READWRITE) != 0
        {
            return SQLITE_CANTOPEN;
        }
        let Ok(mut pending) = PENDING.lock() else {
            return SQLITE_CANTOPEN;
        };
        let Some(snapshot) = pending.take() else {
            return SQLITE_CANTOPEN;
        };
        file.cast::<SnapshotFile>().write(SnapshotFile {
            file: sqlite3_file {
                pMethods: &METHODS.0,
            },
            snapshot,
        });
        if !actual.is_null() {
            *actual = SQLITE_OPEN_READONLY;
        }
    }
    SQLITE_OK
}

unsafe extern "C" fn full_path(
    _: *mut sqlite3_vfs,
    input: *const c_char,
    size: c_int,
    output: *mut c_char,
) -> c_int {
    let path = c"/delivery-snapshot".to_bytes_with_nul();
    // SAFETY: SQLite passes a NUL-terminated input and size bytes of output.
    unsafe {
        if CStr::from_ptr(input).to_bytes() != FILE.as_bytes() || size < path.len() as c_int {
            return SQLITE_CANTOPEN;
        }
        ptr::copy_nonoverlapping(path.as_ptr(), output.cast(), path.len());
    }
    SQLITE_OK
}

unsafe extern "C" fn close(file: *mut sqlite3_file) -> c_int {
    // SAFETY: Only a file initialized by open has this method table.
    unsafe { ptr::drop_in_place(file.cast::<SnapshotFile>()) };
    SQLITE_OK
}

unsafe extern "C" fn read(
    file: *mut sqlite3_file,
    buffer: *mut c_void,
    size: c_int,
    offset: i64,
) -> c_int {
    if size <= 0 || offset < 0 {
        return SQLITE_IOERR_READ;
    }
    // SAFETY: SQLite supplies a live file and size writable bytes.
    let (snapshot, output) = unsafe {
        let snapshot = &(*file.cast::<SnapshotFile>()).snapshot;
        (
            snapshot,
            slice::from_raw_parts_mut(buffer.cast(), size as usize),
        )
    };
    let available = (snapshot.len().saturating_sub(offset as u64)).min(size as u64) as usize;
    output[available..].fill(0);
    if snapshot
        .read(offset as u64, &mut output[..available])
        .is_err()
    {
        return SQLITE_IOERR_READ;
    }
    if available == output.len() {
        SQLITE_OK
    } else {
        SQLITE_IOERR_SHORT_READ
    }
}

unsafe extern "C" fn file_size(file: *mut sqlite3_file, output: *mut i64) -> c_int {
    // SAFETY: SQLite supplies a live file and a writable size output.
    unsafe { *output = (*file.cast::<SnapshotFile>()).snapshot.len() as i64 };
    SQLITE_OK
}

unsafe extern "C" fn access(
    _: *mut sqlite3_vfs,
    _: *const c_char,
    _: c_int,
    output: *mut c_int,
) -> c_int {
    // SAFETY: SQLite passes a writable result pointer. This view has no sidecars.
    unsafe { *output = 0 };
    SQLITE_OK
}

unsafe extern "C" fn no_reserved_lock(_: *mut sqlite3_file, output: *mut c_int) -> c_int {
    // SAFETY: SQLite passes a writable result pointer.
    unsafe { *output = 0 };
    SQLITE_OK
}

unsafe extern "C" fn delete(_: *mut sqlite3_vfs, _: *const c_char, _: c_int) -> c_int {
    SQLITE_READONLY
}

unsafe extern "C" fn write(_: *mut sqlite3_file, _: *const c_void, _: c_int, _: i64) -> c_int {
    SQLITE_READONLY
}

unsafe extern "C" fn truncate(_: *mut sqlite3_file, _: i64) -> c_int {
    SQLITE_READONLY
}

unsafe extern "C" fn readonly(_: *mut sqlite3_file, _: c_int) -> c_int {
    SQLITE_READONLY
}

unsafe extern "C" fn no_lock(_: *mut sqlite3_file, _: c_int) -> c_int {
    SQLITE_OK
}

unsafe extern "C" fn file_control(_: *mut sqlite3_file, _: c_int, _: *mut c_void) -> c_int {
    SQLITE_NOTFOUND
}

unsafe extern "C" fn sector_size(_: *mut sqlite3_file) -> c_int {
    4096
}

unsafe extern "C" fn characteristics(_: *mut sqlite3_file) -> c_int {
    SQLITE_IOCAP_IMMUTABLE
}
