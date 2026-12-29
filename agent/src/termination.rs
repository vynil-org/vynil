//! Relays SIGTERM/SIGINT to the processes started by the backup and restore lanes, so that
//! restic releases its repository lock before the pod dies (#347). The agent is PID 1: without
//! a handler the kernel ignores SIGTERM and the children only get the final SIGKILL.

use common::{Error, Result};
use rustix::process::{Pid, Signal, kill_process};
use std::{
    collections::HashMap,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};
use tokio::signal::unix::{SignalKind, signal};

static TERMINATING: AtomicBool = AtomicBool::new(false);

const POLL: Duration = Duration::from_millis(50);
/// Shell convention for a process stopped by SIGTERM.
const EXIT_TERMINATED: i32 = 143;

struct Process {
    ppid: u32,
    zombie: bool,
    /// Tells a process apart from a later one reusing its pid.
    started: u64,
}

fn install_error(error: &std::io::Error) -> Error {
    Error::Other(format!(
        "AGT-TERM-001 Installing the termination handler failed: {error}"
    ))
}

/// Installs the SIGTERM/SIGINT handlers in the current tokio runtime and returns at once.
///
/// # Errors
///
/// Returns `AGT-TERM-001` if a handler cannot be installed.
pub fn forward_on_termination() -> Result<()> {
    let mut term = signal(SignalKind::terminate()).map_err(|e| install_error(&e))?;
    let mut int = signal(SignalKind::interrupt()).map_err(|e| install_error(&e))?;
    tokio::spawn(async move {
        tokio::select! {
            _ = term.recv() => {},
            _ = int.recv() => {},
        }
        // Set before signalling: the lane fails as soon as its child dies.
        TERMINATING.store(true, Ordering::SeqCst);
        tracing::warn!("Termination requested, stopping child processes");
        std::thread::spawn(|| {
            relay(std::process::id());
            std::process::exit(EXIT_TERMINATED);
        });
    });
    Ok(())
}

/// Never returns while a termination is in progress: the relay ends the process.
pub fn hold_if_terminating() {
    while TERMINATING.load(Ordering::SeqCst) {
        std::thread::park();
    }
}

fn parse_stat(stat: &str) -> Option<Process> {
    // The command name may hold spaces and parentheses: fields start after the last `)`.
    let mut fields = stat.rsplit_once(')')?.1.split_whitespace();
    let zombie = matches!(fields.next()?, "Z" | "X");
    let ppid = fields.next()?.parse().ok()?;
    // starttime is the 22nd field of the line, 17 after ppid.
    let started = fields.nth(17)?.parse().ok()?;
    Some(Process {
        ppid,
        zombie,
        started,
    })
}

fn process_table() -> HashMap<u32, Process> {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return HashMap::new();
    };
    entries
        .filter_map(|entry| {
            let entry = entry.ok()?;
            let pid = entry.file_name().to_str()?.parse().ok()?;
            let stat = std::fs::read_to_string(entry.path().join("stat")).ok()?;
            Some((pid, parse_stat(&stat)?))
        })
        .collect()
}

/// Live processes among the descendants of `root` and of the already known ones, those
/// included: an orphan is no longer below `root` when it is not PID 1.
fn live_targets(table: &HashMap<u32, Process>, root: u32, known: &HashMap<u32, u64>) -> HashMap<u32, u64> {
    let mut targets: HashMap<u32, u64> = known
        .iter()
        .filter(|(pid, started)| {
            table
                .get(pid)
                .is_some_and(|p| !p.zombie && p.started == **started)
        })
        .map(|(pid, started)| (*pid, *started))
        .collect();
    let mut parents: Vec<u32> = targets.keys().copied().chain([root]).collect();
    while let Some(parent) = parents.pop() {
        for (pid, process) in table.iter().filter(|(_, p)| p.ppid == parent) {
            if !process.zombie && *pid != root && targets.insert(*pid, process.started).is_none() {
                parents.push(*pid);
            }
        }
    }
    targets
}

/// Orders `pids` so that a parent comes before its children: a shell whose child dies before
/// it is signalled would end its script without running its `trap`.
fn parents_first(table: &HashMap<u32, Process>, pids: &mut [u32]) {
    pids.sort_by_key(|pid| {
        std::iter::successors(table.get(pid), |p| table.get(&p.ppid))
            .take(table.len())
            .count()
    });
}

/// Whether `pid` was spawned below an already known process: part of its cleanup (a `trap`).
fn below_known(table: &HashMap<u32, Process>, known: &HashMap<u32, u64>, pid: u32) -> bool {
    let mut current = table.get(&pid);
    while let Some(process) = current {
        let parent = process.ppid;
        current = table.get(&parent);
        if current.is_some_and(|p| known.get(&parent) == Some(&p.started)) {
            return true;
        }
    }
    false
}

/// Sends SIGTERM once to every descendant of `root`, then to the commands the lane starts
/// afterwards, but never to what a signalled process spawns to clean up. Returns when none
/// is left alive. No timeout: the pod grace period is the bound.
fn relay(root: u32) {
    let mut known: HashMap<u32, u64> = HashMap::new();
    let mut first_sweep = true;
    loop {
        let table = process_table();
        let targets = live_targets(&table, root, &known);
        if targets.is_empty() {
            return;
        }
        let mut to_signal: Vec<u32> = targets
            .iter()
            .filter(|(pid, started)| {
                known.get(pid) != Some(started) && (first_sweep || !below_known(&table, &known, **pid))
            })
            .map(|(pid, _)| *pid)
            .collect();
        parents_first(&table, &mut to_signal);
        for pid in to_signal {
            if let Some(target) = i32::try_from(pid).ok().and_then(Pid::from_raw)
                && let Err(error) = kill_process(target, Signal::TERM)
            {
                tracing::debug!("SIGTERM to process {pid} failed: {error}");
            }
        }
        known.extend(targets);
        first_sweep = false;
        std::thread::sleep(POLL);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        path::Path,
        process::{Child, Command},
        time::Instant,
    };

    /// Runs `sh -c script` with `$DIR` set to `dir`.
    fn sh(dir: &Path, script: &str) -> Child {
        Command::new("sh")
            .arg("-c")
            .arg(script)
            .env("DIR", dir)
            .spawn()
            .unwrap()
    }

    fn wait_for(path: &Path) {
        let start = Instant::now();
        while !path.exists() {
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "{path:?} never created"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    // Scenario: les petits-enfants sont terminés (termination.sdd)
    #[test]
    fn les_petits_enfants_sont_termines() {
        let dir = tempfile::tempdir().unwrap();
        // root sh -> child sh -> grandchild sh, which records the SIGTERM it gets.
        let mut root = sh(
            dir.path(),
            r#"sh -c 'sh -c "trap \"touch $DIR/termed; exit 0\" TERM; sleep 30 & echo \$\$ > $DIR/pid; touch $DIR/ready; wait" & wait' & wait"#,
        );
        wait_for(&dir.path().join("ready"));
        let pid: u32 = std::fs::read_to_string(dir.path().join("pid"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();

        relay(root.id());

        wait_for(&dir.path().join("termed"));
        assert!(process_table().get(&pid).is_none_or(|p| p.zombie));
        assert!(live_targets(&process_table(), root.id(), &HashMap::new()).is_empty());
        root.wait().unwrap();
    }

    // Scenario: un processus qui nettoie est attendu (termination.sdd)
    #[test]
    fn un_processus_qui_nettoie_est_attendu() {
        let dir = tempfile::tempdir().unwrap();
        // The intermediate shell dies at once, orphaning the one that is still cleaning up.
        let mut root = sh(
            dir.path(),
            r#"sh -c 'sh -c "trap \"sleep 1; touch $DIR/cleaned; exit 0\" TERM; sleep 30 & touch $DIR/ready; wait" & wait' & wait"#,
        );
        wait_for(&dir.path().join("ready"));

        relay(root.id());

        assert!(dir.path().join("cleaned").exists());
        root.wait().unwrap();
    }

    // Scenario: le nettoyage n'est pas interrompu (termination.sdd)
    #[test]
    fn le_nettoyage_n_est_pas_interrompu() {
        let dir = tempfile::tempdir().unwrap();
        // The trap's own command lasts long enough to be seen by several sweeps.
        let mut root = sh(
            dir.path(),
            r#"sh -c 'trap "sleep 1 && touch $DIR/cleaned; exit 0" TERM; sleep 30 & touch $DIR/ready; wait' & wait"#,
        );
        wait_for(&dir.path().join("ready"));

        relay(root.id());

        assert!(dir.path().join("cleaned").exists());
        root.wait().unwrap();
    }

    // Scenario: une commande lancée après le signal est terminée (termination.sdd)
    #[test]
    fn une_commande_lancee_apres_le_signal_est_terminee() {
        let dir = tempfile::tempdir().unwrap();
        // The root is not signalled and goes on to a second command, while a slow cleaner
        // keeps the relay running.
        let mut root = sh(
            dir.path(),
            r#"sh -c 'trap "sleep 2; exit 0" TERM; sleep 30 & touch $DIR/cleaner; wait' & sleep 30; sh -c 'sleep 30'; touch $DIR/second_done"#,
        );
        wait_for(&dir.path().join("cleaner"));
        let start = Instant::now();

        relay(root.id());

        root.wait().unwrap();
        assert!(dir.path().join("second_done").exists());
        assert!(start.elapsed() < Duration::from_secs(20));
    }

    // Scenario: les parents sont signalés avant les enfants (termination.sdd)
    #[test]
    fn les_parents_sont_signales_avant_les_enfants() {
        let process = |ppid| Process {
            ppid,
            zombie: false,
            started: 0,
        };
        let table = HashMap::from([(10, process(1)), (11, process(10)), (12, process(11))]);
        let mut pids = vec![12, 10, 11];

        parents_first(&table, &mut pids);

        assert_eq!(pids, [10, 11, 12]);
    }

    // Scenario: sans terminaison (termination.sdd)
    #[test]
    fn sans_terminaison() {
        hold_if_terminating();
    }

    #[test]
    fn le_nom_de_commande_peut_contenir_des_parentheses() {
        let process = parse_stat("7 (a ) b) Z 3 7 7 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 4242 0").unwrap();
        assert_eq!((process.ppid, process.zombie, process.started), (3, true, 4242));
    }
}
