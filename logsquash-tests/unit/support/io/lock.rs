/// What a test does at a point of `try_lock`, to act as another process (or a person) would in that moment.
enum Hook {
    /// At `"before open"`: renames `from` to `to`.
    // its one test needs a symbolic link, made on Unix only
    #[cfg_attr(not(unix), allow(dead_code))]
    RenameBeforeOpen { from: PathBuf, to: PathBuf },
    /// At `"after open"`: deletes `victim`, once.
    DeleteAfterOpenOnce { victim: PathBuf, deleted: bool },
    /// At every `"after open"`: deletes `victim`.
    DeleteAfterOpenAlways { victim: PathBuf },
}

impl Hook {
    fn run(&mut self, point: &str) {
        match self {
            Hook::RenameBeforeOpen { from, to } if point == "before open" => {
                let _ = std::fs::rename(from, to);
            }
            Hook::DeleteAfterOpenOnce { victim, deleted } if point == "after open" && !*deleted => {
                std::fs::remove_file(victim).unwrap();
                *deleted = true;
            }
            Hook::DeleteAfterOpenAlways { victim } if point == "after open" => std::fs::remove_file(victim).unwrap(),
            _ => {}
        }
    }
}

thread_local! {
    /// Called with `"before open"` and `"after open"` while a lock file is being locked.
    static HOOK: std::cell::RefCell<Option<Hook>> = const { std::cell::RefCell::new(None) };
}

fn hook(point: &str) {
    // taken out while it runs, so that it may lock files itself
    let taken = HOOK.with(|hook| hook.borrow_mut().take());
    if let Some(mut h) = taken {
        h.run(point);
        HOOK.with(|hook| {
            hook.borrow_mut().get_or_insert(h);
        });
    }
}
