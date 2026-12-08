use std::{
    ffi::{CString, OsStr},
    fs,
    mem::MaybeUninit,
    os::{
        fd::AsFd,
        unix::ffi::{OsStrExt, OsStringExt},
    },
    path::PathBuf,
    process::ExitCode,
    sync::atomic::{AtomicBool, Ordering},
};

use ringboard_sdk::core::{
    Error as CoreError, IoErr, LeaveBe, OwnedLockFile, SendKillAndTakeover, acquire_lock_file,
    dirs::push_sockets_prefix,
};
use rustix::fs::{AtFlags, CWD, inotify, inotify::ReadFlags, unlinkat};

pub fn sleep_file_name() -> CString {
    CString::new(sleep_file_name_().into_os_string().into_vec()).unwrap()
}

fn sleep_file_name_() -> PathBuf {
    sockets_file_name("egui/sleep.lock")
}

/// Path of the file whose creation toggles a running instance's visibility.
fn toggle_signal_file_name() -> PathBuf {
    sockets_file_name("egui/toggle.sig")
}

fn sockets_file_name(child: &str) -> PathBuf {
    let mut path = PathBuf::with_capacity("/tmp/.ringboard/username/egui/sleep.lock".len());
    push_sockets_prefix(&mut path);
    path.push(child);
    path
}

pub struct Token(PathBuf, OwnedLockFile);

/// Called by `ringboard-egui toggle`:
/// - No running instance → start one normally (window shows).
/// - Running instance → write the toggle signal file and exit. The instance
///   sees the signal: shown → hidden, hidden → shown. This makes the hotkey
///   a true toggle instead of show-only.
pub fn maybe_open_existing_instance_and_exit() -> Result<Token, CoreError> {
    let path = sleep_file_name_();
    fs::create_dir_all(path.parent().unwrap())
        .map_io_err(|| format!("Failed to create sleep lock file directory: {path:?}"))?;
    if let Ok(lock) = acquire_lock_file(&path, LeaveBe)? {
        Ok(Token(path, lock))
    } else {
        // Another instance is running: signal it to flip visibility.
        let signal = toggle_signal_file_name();
        fs::write(&signal, b"")
            .map_io_err(|| format!("Failed to write toggle signal: {signal:?}"))?;
        ExitCode::SUCCESS.exit_process()
    }
}

pub fn maintain_single_instance(
    stop: &AtomicBool,
    token: Option<Token>,
    mut open: impl FnMut(),
    mut toggle: impl FnMut(),
) -> Result<(), CoreError> {
    let path;
    let mut _lock;
    if let Some(Token(path_, lock_)) = token {
        path = path_;
        _lock = lock_;
    } else {
        path = sleep_file_name_();
    }
    let path_dir = path.parent().unwrap();
    let path_name = path.file_name().unwrap();
    let signal_path = toggle_signal_file_name();
    let signal_name: &OsStr = signal_path.file_name().unwrap();
    let inotify =
        inotify::init(inotify::CreateFlags::empty()).map_io_err(|| "Failed to create inotify.")?;

    let mut watch = None;
    loop {
        if stop.load(Ordering::Relaxed) {
            break Ok(());
        }

        fs::create_dir_all(path_dir)
            .map_io_err(|| format!("Failed to create sleep lock file directory: {path_dir:?}"))?;
        // A leftover signal from a crashed instance must not swallow the
        // next toggle: `fs::write` only fires `IN_CREATE` when the file
        // doesn't already exist.
        let _ = unlinkat(CWD, &signal_path, AtFlags::empty());
        if watch.is_none() {
            let id = inotify::add_watch(
                &inotify,
                path_dir,
                inotify::WatchFlags::MOVE_SELF
                    | inotify::WatchFlags::DELETE_SELF
                    | inotify::WatchFlags::DELETE
                    | inotify::WatchFlags::MOVED_FROM
                    | inotify::WatchFlags::CREATE
                    | inotify::WatchFlags::ONLYDIR
                    | inotify::WatchFlags::MASK_CREATE,
            )
            .map_io_err(|| "Failed to register inotify watch.")?;
            watch = Some(id);
        }
        _lock = acquire_lock_file(&path, SendKillAndTakeover)?;
        wait_for_sleep_cancel(
            &inotify,
            &mut watch,
            path_name,
            signal_name,
            &mut open,
            &mut toggle,
        )?;
    }
}

fn wait_for_sleep_cancel(
    inotify: impl AsFd,
    watch_id: &mut Option<i32>,
    path_name: &OsStr,
    signal_name: &OsStr,
    mut open: impl FnMut(),
    mut toggle: impl FnMut(),
) -> Result<(), CoreError> {
    let mut watch_deleted = false;
    let mut file_changed = false;
    let mut toggle_signalled = false;
    {
        let mut buf = [MaybeUninit::uninit(); 256];
        let mut buf = inotify::Reader::new(&inotify, &mut buf);
        loop {
            let e = buf.next().map_io_err(|| "Failed to read inotify events")?;
            let mut dir_moved = false;
            if Some(e.wd()) == *watch_id {
                dir_moved = e.events().contains(ReadFlags::MOVE_SELF);
                watch_deleted |= e.events().contains(ReadFlags::IGNORED);
                if e.events().contains(ReadFlags::CREATE) {
                    if let Some(f) = e.file_name() {
                        if f.to_bytes() == signal_name.as_bytes() {
                            toggle_signalled = true;
                            // Consume the signal: its presence must not
                            // toggle again on later wakeups.
                            let _ = unlinkat(CWD, &toggle_signal_file_name(), AtFlags::empty());
                        }
                        if f.to_bytes() == path_name.as_bytes() {
                            file_changed = true;
                        }
                    }
                } else if let Some(f) = e.file_name() {
                    file_changed |= f.to_bytes() == path_name.as_bytes();
                }

                if dir_moved && let Some(watch_id) = watch_id.take() {
                    inotify::remove_watch(&inotify, watch_id)
                        .map_io_err(|| "Failed to remove inotify watch.")?;
                }
                if watch_deleted {
                    *watch_id = None;
                }
            }

            if buf.is_buffer_empty() && (dir_moved || watch_deleted || file_changed || toggle_signalled)
            {
                break;
            }
        }
    }
    if toggle_signalled {
        toggle();
    } else {
        open();
    }
    Ok(())
}
