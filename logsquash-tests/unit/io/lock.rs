use super::*;
use std::io::{BufRead, BufReader, Write as _};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

#[test]
fn a_second_lock_in_the_same_process_is_refused_and_a_drop_releases() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("lock");
    let first = FileLock::try_lock(&path).unwrap();
    assert!(matches!(FileLock::try_lock(&path), Err(Error::Locked)));
    // the refused attempt did not open and close a handle: the lock is still held
    assert!(matches!(FileLock::try_lock(&path), Err(Error::Locked)));
    drop(first);
    let again = FileLock::try_lock(&path).unwrap();
    drop(again);
}

#[test]
fn the_content_is_read_and_written_through_the_lock() {
    use std::io::{Read, Seek, SeekFrom, Write};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("lock");
    let lock = FileLock::try_lock(&path).unwrap();
    let mut file = lock.file();
    file.write_all(b"owner").unwrap();
    file.seek(SeekFrom::Start(0)).unwrap();
    let mut text = String::new();
    file.read_to_string(&mut text).unwrap();
    assert_eq!(text, "owner");
    assert!(matches!(FileLock::try_lock(&path), Err(Error::Locked)));
    lock.remove();
    assert!(!path.exists());
    FileLock::try_lock(&path).unwrap();
}

/// Not a test: the body of the child processes of the tests below. `probe` answers each line on its input with
/// whether it could take the lock (`free`) or not (`held`); `old` holds a lock of the whole file, as versions up to
/// 0.2.2 took it, until its input closes.
#[test]
fn child_process_entry() {
    let Ok(spec) = std::env::var("LSQ_LOCK_CHILD") else { return };
    let (role, path) = spec.split_once(':').unwrap();
    let path = Path::new(path);
    let mut out = std::io::stdout();
    match role {
        "probe" => {
            for line in std::io::stdin().lock().lines() {
                line.unwrap();
                let answer = match FileLock::try_lock(path) {
                    Ok(_) => "free",
                    Err(Error::Locked) => "held",
                    Err(e) => panic!("{e}"),
                };
                writeln!(out, "LSQ {answer}").unwrap();
                out.flush().unwrap();
            }
        }
        #[cfg(unix)]
        "old" => {
            let file = OpenOptions::new().read(true).write(true).create(true).truncate(false).open(path).unwrap();
            #[allow(clippy::unnecessary_cast)]
            let whole = libc::flock {
                l_type: libc::F_WRLCK as _,
                l_whence: libc::SEEK_SET as _,
                l_start: 0,
                l_len: 0,
                l_pid: 0,
                #[cfg(any(target_os = "freebsd", target_os = "dragonfly"))]
                l_sysid: 0,
            };
            use std::os::fd::AsRawFd;
            // SAFETY: an open descriptor and the `flock` that `F_SETLK` reads
            #[allow(unsafe_code)]
            let locked = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETLK, &raw const whole) };
            assert_eq!(locked, 0, "{}", std::io::Error::last_os_error());
            writeln!(out, "LSQ held").unwrap();
            out.flush().unwrap();
            for line in std::io::stdin().lock().lines() {
                line.unwrap();
            }
        }
        other => panic!("unknown child role {other}"),
    }
}

struct ChildProcess {
    child: Child,
    input: Option<ChildStdin>,
    output: BufReader<ChildStdout>,
}

impl ChildProcess {
    fn spawn(role: &str, path: &Path) -> Self {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "io::lock::tests::child_process_entry", "--test-threads=1", "--nocapture"])
            .env("LSQ_LOCK_CHILD", format!("{role}:{}", path.display()))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let (input, output) = (child.stdin.take(), BufReader::new(child.stdout.take().unwrap()));
        Self { child, input, output }
    }

    /// The next answer of the child (lines of the test harness are skipped).
    fn answer(&mut self) -> String {
        loop {
            let mut line = String::new();
            assert!(self.output.read_line(&mut line).unwrap() > 0, "the child process ended");
            // the first answer follows the harness's "test <name> ... " on the same line
            if let Some((_, answer)) = line.trim().rsplit_once("LSQ ") {
                return answer.to_owned();
            }
        }
    }

    fn ask(&mut self) -> String {
        let input = self.input.as_mut().unwrap();
        input.write_all(b"?\n").unwrap();
        input.flush().unwrap();
        self.answer()
    }
}

impl Drop for ChildProcess {
    fn drop(&mut self) {
        self.input = None; // the child ends when its input closes
        let _ = self.child.wait();
    }
}

/// A lock taken right after another one of the same file was dropped must not be released by the late close of the
/// dropped lock's handle (closing any handle of a file releases the locks of the process on it).
#[test]
fn a_drop_racing_a_lock_never_leaves_two_holders() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("lock");
    let probe = Mutex::new(ChildProcess::spawn("probe", &path));
    let rounds = 2000;
    std::thread::scope(|scope| {
        for _ in 0..8 {
            scope.spawn(|| {
                let mut taken = 0;
                while taken < rounds {
                    let Ok(lock) = FileLock::try_lock(&path) else {
                        std::thread::yield_now();
                        continue;
                    };
                    taken += 1;
                    // one in 50: asking the other process takes long compared to the race
                    if taken % 50 == 0 {
                        assert_eq!(probe.lock().unwrap().ask(), "held", "another process could take a lock that is held");
                    }
                    drop(lock);
                }
            });
        }
    });
    // and it is free once every holder is gone
    assert_eq!(probe.lock().unwrap().ask(), "free");
}

fn with_hook<R>(hook: Hook, f: impl FnOnce() -> R) -> R {
    HOOK.with(|slot| *slot.borrow_mut() = Some(hook));
    let result = f();
    HOOK.with(|slot| *slot.borrow_mut() = None);
    result
}

/// A handle opened on a file this process has locked (the path named another file a moment before) is kept until
/// the lock is released: closing it would release the lock.
#[cfg(unix)]
#[test]
fn a_handle_opened_on_a_locked_file_is_kept_until_the_lock_is_released() {
    let dir = tempfile::tempdir().unwrap();
    let (path, link, other) = (dir.path().join("lock"), dir.path().join("link"), dir.path().join("other"));
    let lock = FileLock::try_lock(&path).unwrap();
    std::fs::hard_link(&path, &link).unwrap();
    std::fs::write(&other, b"").unwrap();
    // `other` becomes the locked file between the check of the table and the open
    let refused = with_hook(Hook::RenameBeforeOpen { from: link.clone(), to: other.clone() }, || FileLock::try_lock(&other));
    assert!(matches!(refused, Err(Error::Locked)));
    assert_eq!(table().as_ref().unwrap()[&lock.key].unused.len(), 1);
    let mut probe = ChildProcess::spawn("probe", &path);
    assert_eq!(probe.ask(), "held", "the refused attempt released the lock");
    let key = lock.key.clone();
    drop(lock);
    assert!(!table().as_ref().unwrap().contains_key(&key));
    assert_eq!(probe.ask(), "free");
}

/// A lock file deleted by its holder between another process's open and lock (`FileLock::remove`): that process
/// must not come back with a lock on the deleted file while a third one locks a new file of the same name.
#[test]
fn a_lock_on_a_deleted_file_is_not_returned() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("lock");
    std::fs::write(&path, b"").unwrap();
    let lock = with_hook(Hook::DeleteAfterOpenOnce { victim: path.clone(), deleted: false }, || FileLock::try_lock(&path)).unwrap();
    assert_eq!(key_of_path(&path).unwrap(), lock.key, "the lock is on a file the path does not name");
    let mut probe = ChildProcess::spawn("probe", &path);
    assert_eq!(probe.ask(), "held");
}

/// A lock file that is replaced every time gives an error, not an endless loop.
#[test]
fn a_lock_file_that_keeps_being_replaced_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("lock");
    let result = with_hook(Hook::DeleteAfterOpenAlways { victim: path.clone() }, || FileLock::try_lock(&path));
    assert!(matches!(result, Err(Error::Io(_))));
}

/// Writers up to 0.2.2 lock the whole file; the byte lock must still see them, and they it.
#[cfg(unix)]
#[test]
fn a_lock_of_the_whole_file_excludes_the_byte_lock() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("lock");
    let mut old = ChildProcess::spawn("old", &path);
    assert_eq!(old.answer(), "held");
    assert!(matches!(FileLock::try_lock(&path), Err(Error::Locked)));
    drop(old);
    FileLock::try_lock(&path).unwrap();
}
