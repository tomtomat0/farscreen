//! What takes the place of a job object on Linux: every child leads a process group, which is
//! killed as a whole, and has a parent death signal, so that the kernel ends it when we crash or
//! are killed.
//!
//! The kernel sends that signal when the *thread* that started the child ends, not the process.
//! Children are asked for on threads that come and go (a player's, the blocking pool's), so one
//! thread that never ends starts all of them, and also collects the ones that were killed.
//!
//! The signal reaches the child itself only. What a child started in turn, and a program that
//! gains rights when it starts (the kernel clears the signal then; `/snap/bin/ffmpeg` runs one),
//! outlives a crash until it writes into its closed pipe. An ordinary end kills the group.

#![allow(unsafe_code)]

use std::io;
use std::os::unix::process::CommandExt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::process::{Child, ChildStdout, Command};
use std::sync::{Mutex, PoisonError, mpsc};
use std::time::Duration;

/// How often killed children are looked at until they are gone.
const REAP_POLL: Duration = Duration::from_millis(50);

/// Whether a process with this id runs. One we may not look at counts as running.
pub(crate) fn process_alive(pid: u32) -> bool {
    // 0 would mean our own group.
    let Some(pid) = libc::pid_t::try_from(pid).ok().filter(|pid| *pid > 0) else {
        return false;
    };
    // SAFETY: signal 0 only asks whether the process is there.
    let there = unsafe { libc::kill(pid, 0) } == 0;
    there || io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// Kills a child and everything in its group. Only for a child that was started by [`tie`] and not
/// waited for yet: after that its number may belong to somebody else.
pub(crate) fn kill_group(leader: u32) {
    let Some(leader) = libc::pid_t::try_from(leader).ok().filter(|pid| *pid > 1) else {
        return;
    };
    // SAFETY: plain call. Failure means that they are gone already.
    let _ = unsafe { libc::kill(-leader, libc::SIGKILL) };
}

/// Gives the child a process group of its own and lets it end with the thread that starts it.
/// That must be the starter thread: see [`on_starter`].
pub(crate) fn tie(command: &mut Command) {
    tie_to(command, std::process::id());
}

fn tie_to(command: &mut Command, parent: u32) {
    command.process_group(0);
    let die_with_parent = move || {
        // SAFETY: a plain system call, allowed between fork and exec.
        let set = unsafe {
            libc::prctl(
                libc::PR_SET_PDEATHSIG,
                libc::SIGKILL as libc::c_ulong,
                0,
                0,
                0,
            )
        };
        if set != 0 {
            return Err(io::Error::last_os_error());
        }
        // A parent that ended before the call sends no signal any more. Somebody else is the
        // parent then.
        // SAFETY: both are plain system calls, allowed between fork and exec.
        unsafe {
            if u32::try_from(libc::getppid()) != Ok(parent) {
                libc::_exit(1);
            }
        }
        Ok(())
    };
    // SAFETY: the closure makes three system calls and allocates nothing.
    unsafe { command.pre_exec(die_with_parent) };
}

enum Order {
    Start(Box<dyn FnOnce() + Send>),
    Reap(Child),
}

/// The way to the starter thread, once there is one.
static STARTER: Mutex<Option<mpsc::Sender<Order>>> = Mutex::new(None);

fn order(order: Order) -> io::Result<()> {
    let mut starter = STARTER.lock().unwrap_or_else(PoisonError::into_inner);
    let sender = match &*starter {
        Some(sender) => sender,
        None => {
            let (sender, orders) = mpsc::channel();
            std::thread::Builder::new()
                .name("farscreen-children".into())
                .spawn(move || take_orders(&orders))?;
            starter.insert(sender)
        }
    };
    sender
        .send(order)
        .map_err(|_| io::Error::other("the thread that starts programs is gone"))
}

/// The starter thread. It must not end or panic while we run: every child would be killed.
fn take_orders(orders: &mpsc::Receiver<Order>) {
    let mut killed: Vec<Child> = Vec::new();
    loop {
        let next = if killed.is_empty() {
            orders
                .recv()
                .map_err(|_| mpsc::RecvTimeoutError::Disconnected)
        } else {
            orders.recv_timeout(REAP_POLL)
        };
        match next {
            Ok(Order::Start(start)) => {
                // A panic drops the way back, which the asking thread takes as an error.
                let _ = catch_unwind(AssertUnwindSafe(start));
            }
            Ok(Order::Reap(child)) => killed.push(child),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            // Never: the sender is static.
            Err(mpsc::RecvTimeoutError::Disconnected) => return,
        }
        killed.retain_mut(|child| matches!(child.try_wait(), Ok(None)));
    }
}

/// Runs `start` on the thread that never ends and waits for its result. Starting a child is the
/// only thing to do there: everything else would hold up the other children.
pub(crate) fn on_starter<T: Send + 'static>(
    start: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    let (tx, rx) = mpsc::sync_channel(1);
    order(Order::Start(Box::new(move || {
        let _ = tx.send(start());
    })))?;
    rx.recv()
        .map_err(|_| io::Error::other("starting a program failed"))?
}

/// A child of the starter thread. Dropping it kills its group.
pub(crate) struct Tied(Option<Child>);

impl Tied {
    /// Starts `command` in a group of its own, to end with this process. Also gives its stdout
    /// when that is a pipe.
    pub(crate) fn start(mut command: Command) -> io::Result<(Self, Option<ChildStdout>)> {
        tie(&mut command);
        let mut child = on_starter(move || command.spawn())?;
        let stdout = child.stdout.take();
        Ok((Self(Some(child)), stdout))
    }

    /// The process id (tests).
    #[cfg(test)]
    pub(crate) fn id(&self) -> u32 {
        self.0.as_ref().map_or(0, Child::id)
    }
}

impl Drop for Tied {
    fn drop(&mut self) {
        let Some(child) = self.0.take() else { return };
        kill_group(child.id());
        // Collected on the starter thread: a process that hangs in the kernel goes only when its
        // disk answers, and the thread that drops this must not wait for that.
        let _ = order(Order::Reap(child));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::tests::{alive, gone_within, sleeper};
    use crate::tools::{decode, spawn_system, strings};
    use farscreen_core::testing::TempFolder;
    use std::io::{BufRead, BufReader};
    use std::path::Path;
    use std::thread;

    const SOON: Duration = Duration::from_secs(5);

    #[test]
    fn this_process_is_alive_and_a_made_up_one_is_not() {
        assert!(process_alive(std::process::id()));
        assert!(process_alive(1), "also one of somebody else");
        for pid in [0, 0x7FFF_FFF0, u32::MAX] {
            assert!(!process_alive(pid), "{pid}");
        }
    }

    /// The trap: the signal comes when the starting thread ends. Without the starter thread the
    /// child is killed, with it both ways of starting ffmpeg survive the thread that asked.
    #[test]
    fn a_child_outlives_the_thread_that_asked_for_it() {
        let (sleep, args) = sleeper();
        let naive = {
            let (sleep, args) = (sleep.clone(), args.clone());
            thread::spawn(move || {
                let mut command = Command::new(sleep);
                command.args(args);
                tie(&mut command);
                command.spawn().unwrap()
            })
        };
        let mut naive = naive.join().unwrap();
        assert!(gone_within(naive.id(), SOON), "the signal is set");
        naive.wait().unwrap();

        let (decoding, tool) = thread::spawn(move || {
            let decoding = decode::start(&sleep, &args).unwrap();
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let tool = runtime.block_on(async {
                let proc = spawn_system(&sleep, &args).unwrap();
                let pid = proc.id().unwrap();
                // Dropping it would end it, which is not the question here.
                std::mem::forget(proc);
                pid
            });
            (decoding, tool)
        })
        .join()
        .unwrap();
        thread::sleep(Duration::from_millis(500));
        assert!(alive(decoding.0.id()), "the decoder's child");
        assert!(alive(tool), "the child of the async tools");
        let pid = decoding.0.id();
        drop(decoding);
        kill_group(tool);
        assert!(gone_within(pid, SOON) && gone_within(tool, SOON));
    }

    #[test]
    fn dropping_a_child_ends_what_it_started_and_leaves_no_zombie() {
        let args = strings(["-c", "sleep 60 & echo $!; wait"]);
        let (child, out) = decode::start(Path::new("/bin/sh"), &args).unwrap();
        let mut line = String::new();
        BufReader::new(out).read_line(&mut line).unwrap();
        let grandchild: u32 = line.trim().parse().unwrap();
        let pid = child.id();
        assert!(alive(pid) && alive(grandchild));
        drop(child);
        assert!(gone_within(pid, SOON) && gone_within(grandchild, SOON));
        let end = std::time::Instant::now() + SOON;
        while Path::new(&format!("/proc/{pid}")).exists() {
            assert!(std::time::Instant::now() < end, "{pid} stays as a zombie");
            thread::sleep(Duration::from_millis(20));
        }
    }

    /// The parent ended between fork and prctl: the child sees another parent and does not start
    /// the program.
    #[test]
    fn a_child_whose_parent_is_gone_already_starts_nothing() {
        let dir = TempFolder::new();
        let mark = dir.path().join("mark");
        for (parent, runs) in [(std::process::id(), true), (std::process::id() + 1, false)] {
            let mut command = Command::new("/bin/touch");
            command.arg(&mark);
            tie_to(&mut command, parent);
            let mut child = on_starter(move || command.spawn()).unwrap();
            assert_eq!(child.wait().unwrap().success(), runs);
            assert_eq!(mark.exists(), runs);
            let _ = std::fs::remove_file(&mark);
        }
    }

    #[test]
    fn a_start_that_panics_or_fails_costs_no_other_child() {
        let (sleep, args) = sleeper();
        let (child, _out) = decode::start(&sleep, &args).unwrap();
        assert!(on_starter(|| -> io::Result<()> { panic!("on purpose") }).is_err());
        assert!(decode::start(Path::new("/no/such/ffmpeg"), &[]).is_err());
        thread::sleep(Duration::from_millis(200));
        assert!(alive(child.id()));
    }
}
