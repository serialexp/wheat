//! Track whether the descriptor behind a mutation came from a held-directory open.
use std::{cell::RefCell, collections::HashMap, rc::Rc};

use super::split_args;

#[derive(Clone, Copy)]
struct Open {
    anchored: bool,
    held_directory: bool,
    writable: bool,
    close_on_exec: bool,
}

type Files = Rc<RefCell<HashMap<u32, Open>>>;

#[derive(Default)]
pub(super) struct Descriptors {
    tasks: HashMap<u32, Files>,
}

impl Descriptors {
    pub(super) fn remove(&mut self, task: u32) {
        self.tasks.remove(&task);
    }

    pub(super) fn fork(&mut self, task: u32, child: u32, share: bool) {
        let files = self.tasks.entry(task).or_default();
        let inherited = if share {
            Rc::clone(files)
        } else {
            Rc::new(RefCell::new(files.borrow().clone()))
        };
        self.tasks.insert(child, inherited);
    }

    pub(super) fn open(&mut self, task: u32, result: &str, flags: &str, anchored: bool) {
        if let Some(fd) = number(result) {
            self.tasks.entry(task).or_default().borrow_mut().insert(
                fd,
                Open {
                    anchored,
                    held_directory: anchored
                        && flags.contains("O_DIRECTORY")
                        && flags.contains("O_NOFOLLOW"),
                    writable: flags.contains("O_RDWR") || flags.contains("O_WRONLY"),
                    close_on_exec: flags.contains("O_CLOEXEC"),
                },
            );
        }
    }

    pub(super) fn observe(
        &mut self,
        task: u32,
        call: &str,
        arguments: &str,
        result: &str,
    ) -> Result<(), String> {
        if result.starts_with('-') {
            return Ok(());
        }
        match call {
            "execve" | "execveat" => {
                if let Some(files) = self.tasks.get_mut(&task) {
                    // exec breaks CLONE_FILES sharing before closing marked files.
                    Rc::make_mut(files)
                        .get_mut()
                        .retain(|_, fd| !fd.close_on_exec);
                }
            }
            "close" => {
                if let (Some(files), Some(fd)) = (self.tasks.get(&task), number(arguments)) {
                    files.borrow_mut().remove(&fd);
                }
            }
            "close_range" => {
                let args = split_args(arguments)?;
                if let (Some(files), Some(first), Some(last)) = (
                    self.tasks.get_mut(&task),
                    number(args[0]),
                    number(args[1]).or_else(|| (args[1] == "~0U").then_some(u32::MAX)),
                ) {
                    let flags = args[2];
                    if flags.contains("CLOSE_RANGE_UNSHARE") {
                        Rc::make_mut(files);
                    }
                    files.borrow_mut().retain(|fd, open| {
                        if !(first..=last).contains(fd) {
                            true
                        } else if flags.contains("CLOSE_RANGE_CLOEXEC") {
                            open.close_on_exec = true;
                            true
                        } else {
                            false
                        }
                    });
                }
            }
            "dup" | "dup2" | "dup3" | "fcntl" => {
                let Some(files) = self.tasks.get(&task) else {
                    return Ok(());
                };
                let args = split_args(arguments)?;
                let mut files = files.borrow_mut();
                let Some(source) = number(args[0]) else {
                    return Ok(());
                };
                let flags = if call == "fcntl" {
                    match args.get(1).copied() {
                        Some("F_DUPFD") => "",
                        Some("F_DUPFD_CLOEXEC") => "O_CLOEXEC",
                        Some("F_SETFD") => {
                            if let Some(open) = files.get_mut(&source) {
                                open.close_on_exec = args[2].contains("FD_CLOEXEC");
                            }
                            return Ok(());
                        }
                        _ => return Ok(()),
                    }
                } else {
                    args.get(2).copied().unwrap_or_default()
                };
                if let Some(destination) = number(result)
                    && destination != source
                {
                    if let Some(open) = files.get(&source).copied() {
                        files.insert(
                            destination,
                            Open {
                                close_on_exec: flags.contains("O_CLOEXEC"),
                                ..open
                            },
                        );
                    } else {
                        files.remove(&destination);
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }

    pub(super) fn unanchored<'s>(
        &self,
        task: u32,
        call: &str,
        arguments: &'s str,
    ) -> Result<Option<&'s str>, String> {
        let fd = match call {
            "write" | "pwrite64" | "writev" | "pwritev" | "pwritev2" | "ftruncate"
            | "ftruncate64" | "fallocate" => {
                // Avoid parsing potentially large data buffers. The descriptor
                // annotation can itself contain commas (a valid pathname).
                let end = arguments.find(", ");
                let fd = if let Some(end) = end
                    && arguments[..end].contains('<')
                {
                    arguments.match_indices('>').find_map(|(i, _)| {
                        let tail = &arguments[i + 1..];
                        let tail = tail.strip_prefix("(deleted)").unwrap_or(tail);
                        tail.starts_with(',')
                            .then_some(&arguments[..arguments.len() - tail.len()])
                    })
                } else {
                    end.map(|i| &arguments[..i])
                };
                fd
            }
            "mmap" | "mmap2" => {
                let args = split_args(arguments)?;
                if !args[3].contains("MAP_SHARED") {
                    return Ok(None);
                }
                let fd = args[4];
                // A shared read-only view of a writable FD can gain write access
                // later with mprotect, even after the FD itself has been closed.
                if !args[2].contains("PROT_WRITE")
                    && !self.get(task, fd).is_some_and(|open| open.writable)
                {
                    return Ok(None);
                }
                Some(fd)
            }
            _ => None,
        };
        Ok(fd.and_then(|fd| self.unanchored_fd(task, fd)))
    }

    pub(super) fn unanchored_fd<'s>(&self, task: u32, fd: &'s str) -> Option<&'s str> {
        (!self.get(task, fd).is_some_and(|open| open.anchored)).then_some(fd)
    }

    pub(super) fn held_directory(&self, task: u32, fd: u32) -> bool {
        self.tasks.get(&task).is_some_and(|files| {
            files
                .borrow()
                .get(&fd)
                .is_some_and(|open| open.held_directory)
        })
    }

    fn get(&self, task: u32, fd: &str) -> Option<Open> {
        self.tasks.get(&task)?.borrow().get(&number(fd)?).copied()
    }
}

pub(super) fn number(arg: &str) -> Option<u32> {
    let end = arg.find(|c: char| !c.is_ascii_digit()).unwrap_or(arg.len());
    arg[..end].parse().ok()
}
