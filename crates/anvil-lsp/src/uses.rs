//! What uses of a name mean, asked to clangd one file at a time.
//!
//! clangd's index does not link every use to the symbol being renamed: it files the uses of a
//! name brought in by `using ns::Name;` under that declaration, and knows nothing about those
//! in code it cannot resolve. Only parsing the file tells them apart.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::client::{LspClient, Meaning, Meanings, Probe};
use crate::error::{LspError, Result};
use crate::leftover::CodeUse;
use crate::types::{LocationItem, SymbolItem};

/// Files parsed at once. Each one can take a few hundred MB while clangd works on it.
const MAX_WORKERS: usize = 8;
const MB_PER_WORKER: u64 = 768;
/// Symbols of the same name looked up to explain uses clangd did not resolve in their file.
const MAX_NAMESAKES: usize = 32;

/// USR of a `using ns::Name;` declaration.
pub(crate) fn is_using_usr(usr: &str) -> bool {
    usr.contains("@UD@")
}

/// The symbol a rename of `usr` renames: the class, for its constructors and destructor.
pub(crate) fn renamed_usr(usr: &str) -> &str {
    if let Some((class, function)) = usr.rsplit_once("@F@") {
        let name = function.split('#').next().unwrap_or("").trim_start_matches('~');
        if !name.is_empty() && name == last_name(class) {
            return class;
        }
    }
    // A constructor template: `@FT@>1#TBox#t0.0#` for `template <class T> Box(T)`.
    if let Some((class, function)) = usr.rsplit_once("@FT@") {
        let class_name = last_name(class);
        let is_name = |part: &str| ["T", "pT"].iter().any(|p| part.strip_prefix(p) == Some(class_name));
        if !class_name.is_empty() && function.split('#').any(is_name) {
            return class;
        }
    }
    usr
}

fn last_name(usr: &str) -> &str {
    usr.rsplit(['@', '>']).next().unwrap_or("")
}

/// Name of the namespace or class `usr` belongs to; empty for the global namespace.
pub(crate) fn owner_name(usr: &str) -> &str {
    let function = ["@F@", "@FT@"].iter().filter_map(|k| usr.find(k)).min();
    let kinds = ["@S@", "@ST>", "@SP>", "@E@", "@U@", "@T@"];
    let at = function
        .or_else(|| kinds.iter().filter_map(|k| usr.rfind(k)).max())
        .or_else(|| usr.rfind('@'));
    let owner = &usr[..at.unwrap_or(0)];
    if owner.contains('@') {
        last_name(owner)
    } else {
        ""
    }
}

/// Whether a `using ns::name;` that means `usrs` also brings in something that a rename of
/// `target` leaves with the old name: other overloads, or a function named like a class.
pub(crate) fn is_shared_using(target: &HashSet<String>, usrs: &[String]) -> bool {
    let is_function = |usr: &str| usr.contains("@F@") || usr.contains("@FT@");
    let meant: HashSet<&str> = usrs
        .iter()
        .filter(|u| !is_using_usr(u))
        .map(|u| renamed_usr(u))
        .collect();
    if target.iter().any(|t| is_function(t)) {
        meant.len() > 1 || meant.iter().any(|u| !target.contains(*u))
    } else {
        // An alias comes with the type it names, so other types say nothing.
        meant.iter().any(|u| is_function(u) && !target.contains(*u))
    }
}

/// Whether both are functions of the same namespace or class: one `using` declaration brings
/// in all the overloads of a name.
pub(crate) fn may_be_overloads(a: &str, b: &str) -> bool {
    let owner = |usr: &str| {
        let at = usr.find("@F@").or_else(|| usr.find("@FT@"))?;
        Some(usr[..at].to_string())
    };
    owner(a).is_some_and(|o| owner(b) == Some(o))
}

/// Questions about the uses of one name.
pub(crate) struct Survey<'a> {
    pub client: &'a LspClient,
    pub name: &'a str,
    /// USRs of the symbol being renamed.
    pub target: &'a HashSet<String>,
    /// The rename edits a `using ns::Name;` declaration.
    pub using: bool,
    /// Given a use and its USRs: whether there is no point in asking about more files.
    pub enough: &'a (dyn Fn(&CodeUse, &[String]) -> bool + Sync),
    pub deadline: Instant,
    pub cancel: Option<&'a AtomicBool>,
}

pub(crate) type Answers<'a> = HashMap<&'a CodeUse, Meaning>;

struct State<'a> {
    /// Files not looked at yet.
    queue: VecDeque<&'a Path>,
    answers: Answers<'a>,
    /// Other symbols whose occurrences were already looked up.
    explained: HashSet<String>,
}

impl<'a> Survey<'a> {
    /// What each use means. The files are taken in the order of `uses`. Uses that nobody could be
    /// asked about before the deadline are missing from the result. Also tells whether this
    /// call added to what earlier ones found out.
    pub(crate) fn run(&self, uses: &'a [CodeUse]) -> Result<(Answers<'a>, bool)> {
        let mut by_file: HashMap<&Path, Vec<&CodeUse>> = HashMap::new();
        let mut queue = VecDeque::new();
        for u in uses {
            let in_file = by_file.entry(&u.file).or_default();
            if in_file.is_empty() {
                queue.push_back(u.file.as_path());
            }
            in_file.push(u);
        }
        // Locations come back with canonical paths or the ones of compile_commands.json.
        let canonical: HashMap<PathBuf, &Path> = by_file
            .keys()
            .filter_map(|f| Some((std::fs::canonicalize(f).ok()?, *f)))
            .collect();
        let (generation, known) = self.client.known_meanings();
        let answers: Answers<'_> = uses
            .iter()
            .filter_map(|u| Some((u, known.get(&(u.file.clone(), u.line, u.character))?.clone())))
            .filter(|(_, m)| !(m.inferred && self.may_come_from_using(&m.usrs)))
            .collect();
        let before = answers.len();
        let state = Mutex::new(State {
            queue,
            answers,
            explained: HashSet::new(),
        });
        let ctx = Context {
            survey: self,
            by_file,
            canonical,
            state,
        };

        let workers = worker_count().min(ctx.by_file.len());
        let asked = std::thread::scope(|scope| {
            let threads: Vec<_> = (0..workers).map(|_| scope.spawn(|| ctx.work())).collect();
            threads.into_iter().try_for_each(|t| t.join().unwrap_or(Ok(())))
        });
        let outcome = asked.and_then(|()| ctx.explain_unresolved());
        let answers = ctx.state.into_inner().unwrap_or_else(|e| e.into_inner()).answers;
        // Kept even if the call was cancelled: the next one goes on from here.
        let found: Meanings = answers
            .iter()
            .map(|(u, m)| ((u.file.clone(), u.line, u.character), m.clone()))
            .collect();
        self.client.keep_meanings(generation, found);
        let progress = answers.len() > before;
        outcome.map(|()| (answers, progress))
    }

    /// Whether the project has another overload of the function being renamed. For when clangd
    /// cannot tell what a `using` declaration means.
    pub(crate) fn has_other_overload(&self) -> Result<bool> {
        let mut other = false;
        self.each_namesake(|_, _, usrs| {
            other |= usrs.iter().any(|usr| {
                // A specialization changes along with its template.
                !usr.contains('<') && !self.target.contains(usr) && self.target.iter().any(|t| may_be_overloads(usr, t))
            });
            Ok(!other)
        })?;
        Ok(other)
    }

    /// Call `f` with each symbol of this name declared in the project, until it returns `false`.
    fn each_namesake(&self, mut f: impl FnMut(&Probe<'_>, &SymbolItem, &[String]) -> Result<bool>) -> Result<()> {
        let Some(left) = self.left() else { return Ok(()) };
        let found = match self.client.workspace_symbols_with_cancel(self.name, left, self.cancel) {
            Ok(found) => found,
            Err(LspError::Cancelled) => return Err(LspError::Cancelled),
            Err(_) => return Ok(()),
        };
        let root = self.client.workspace_root();
        let namesakes = found
            .into_iter()
            .filter(|n| n.name == self.name && n.file.as_deref().is_some_and(|f| f.starts_with(root)))
            .take(MAX_NAMESAKES);
        for n in namesakes {
            let Some(left) = self.left() else { break };
            let Some(Ok(probe)) = n.file.as_deref().map(|f| self.client.probe(f)) else {
                continue;
            };
            match self
                .client
                .probe_usrs(&probe, self.name, n.line, n.col, left, self.cancel)
            {
                Ok(usrs) => {
                    if !f(&probe, &n, &usrs)? {
                        break;
                    }
                }
                Err(LspError::Cancelled) => return Err(LspError::Cancelled),
                Err(_) => {}
            }
        }
        Ok(())
    }

    /// The renamed `using` declaration may be how the name got its meaning, and only an answer
    /// about the use itself tells.
    fn may_come_from_using(&self, usrs: &[String]) -> bool {
        self.using
            && usrs
                .iter()
                .any(|usr| self.target.iter().any(|t| may_be_overloads(usr, t)))
    }

    /// Time left for one more request.
    fn left(&self) -> Option<Duration> {
        let left = self.deadline.saturating_duration_since(Instant::now());
        (!left.is_zero()).then_some(left)
    }
}

struct Context<'s, 'a> {
    survey: &'s Survey<'a>,
    by_file: HashMap<&'a Path, Vec<&'a CodeUse>>,
    canonical: HashMap<PathBuf, &'a Path>,
    state: Mutex<State<'a>>,
}

impl<'a> Context<'_, 'a> {
    fn lock(&self) -> std::sync::MutexGuard<'_, State<'a>> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Ask about the uses of one file after the other.
    fn work(&self) -> Result<()> {
        let s = self.survey;
        loop {
            let next = {
                let mut state = self.lock();
                loop {
                    let Some(file) = state.queue.pop_front() else {
                        break None;
                    };
                    if self.by_file[file].iter().any(|u| !state.answers.contains_key(u)) {
                        break Some(file);
                    }
                }
            };
            let Some(file) = next else { return Ok(()) };
            if s.left().is_none() {
                return Ok(());
            }
            let probe = s.client.probe(file);
            for &u in &self.by_file[file] {
                if self.lock().answers.contains_key(u) {
                    continue;
                }
                let Some(left) = s.left() else { return Ok(()) };
                let answer = match &probe {
                    Ok(p) => s
                        .client
                        .probe_usrs(p, s.name, u.line + 1, u.character + 1, left, s.cancel),
                    Err(_) => Ok(Vec::new()),
                };
                let usrs = match answer {
                    Ok(usrs) => usrs,
                    Err(LspError::Cancelled) => return Err(LspError::Cancelled),
                    // No answer is not the same as an answer that says nothing.
                    Err(LspError::Timeout { .. } | LspError::Disconnected { .. }) => return Ok(()),
                    Err(_) => Vec::new(),
                };
                {
                    let mut state = self.lock();
                    if (s.enough)(u, &usrs) {
                        // The files before this one are still finished by whoever has them.
                        state.queue.clear();
                    }
                    let meaning = Meaning {
                        usrs: usrs.clone(),
                        inferred: false,
                    };
                    state.answers.insert(u, meaning);
                }
                if let Ok(p) = &probe {
                    self.explain(p, (u.line + 1, u.character + 1), &usrs, false)?;
                }
            }
            // Whether an unknown name matters depends on the errors: learn them while it is open.
            let unknown = {
                let state = self.lock();
                self.by_file[file].iter().any(|u| !u.qualified && state.unexplained(u))
            };
            if unknown && probe.is_ok() {
                s.client.is_broken(file, s.deadline, s.cancel)?;
            }
        }
    }

    /// The use at `at` means another symbol: so do all the occurrences the index has of it,
    /// and their files need not be parsed. `last`: nobody will be asked about them any more.
    fn explain(&self, probe: &Probe<'_>, at: (u32, u32), usrs: &[String], last: bool) -> Result<()> {
        let s = self.survey;
        // The occurrences filed under a `using` declaration may mean any overload.
        if usrs.is_empty()
            || usrs
                .iter()
                .any(|usr| is_using_usr(usr) || s.target.contains(renamed_usr(usr)))
            || (!last && s.may_come_from_using(usrs))
        {
            return Ok(());
        }
        {
            let mut state = self.lock();
            if !state.explained.insert(usrs.join(" ")) {
                return Ok(());
            }
            if !self.by_file.values().flatten().any(|u| state.unexplained(u)) {
                return Ok(());
            }
        }
        let Some(left) = s.left() else { return Ok(()) };
        match s.client.probe_references(probe, at, left, s.cancel) {
            Ok(found) => {
                self.record(&found, usrs);
                Ok(())
            }
            Err(LspError::Cancelled) => Err(LspError::Cancelled),
            Err(_) => Ok(()),
        }
    }

    fn record(&self, found: &[LocationItem], usrs: &[String]) {
        let mut paths: HashMap<&Path, Option<&Path>> = HashMap::new();
        let mut places: HashSet<(&Path, u32, u32)> = HashSet::new();
        for l in found {
            let file = *paths.entry(&l.file).or_insert_with(|| {
                let canonical = std::fs::canonicalize(&l.file).ok()?;
                self.canonical.get(&canonical).copied()
            });
            if let Some(file) = file {
                places.insert((file, l.line, l.col));
            }
        }
        let files: HashSet<&Path> = places.iter().map(|p| p.0).collect();
        let mut state = self.lock();
        for file in files {
            for &u in &self.by_file[file] {
                if places.contains(&(file, u.line + 1, u.character + 1)) && state.unexplained(u) {
                    let meaning = Meaning {
                        usrs: usrs.to_vec(),
                        inferred: true,
                    };
                    state.answers.insert(u, meaning);
                }
            }
        }
    }

    /// A header that relies on what its users include first means nothing by itself, but the
    /// index has its uses of the project's other symbols of this name.
    fn explain_unresolved(&self) -> Result<()> {
        let unresolved = || self.lock().answers.values().any(|m| m.usrs.is_empty());
        if !unresolved() {
            return Ok(());
        }
        self.survey.each_namesake(|probe, n, usrs| {
            self.explain(probe, (n.line, n.col), usrs, true)?;
            Ok(unresolved())
        })
    }
}

impl State<'_> {
    fn unexplained(&self, u: &CodeUse) -> bool {
        self.answers.get(u).is_none_or(|m| m.usrs.is_empty())
    }
}

/// As many files at once as the processors and the free memory allow.
fn worker_count() -> usize {
    let cores = std::thread::available_parallelism().map_or(2, usize::from);
    let free = std::fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|text| free_mb(&text))
        .map_or(2, |mb| (mb / MB_PER_WORKER) as usize);
    cores.min(free).clamp(1, MAX_WORKERS)
}

fn free_mb(meminfo: &str) -> Option<u64> {
    let line = meminfo.lines().find_map(|l| l.strip_prefix("MemAvailable:"))?;
    Some(line.split_whitespace().next()?.parse::<u64>().ok()? / 1024)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usrs_tell_overloads_and_constructors() {
        assert!(may_be_overloads("c:@N@a@F@f#I#", "c:@N@a@FT@>1#Tf#t0.0#"));
        assert!(!may_be_overloads("c:@N@a@F@f#I#", "c:@N@b@F@f#I#"));
        assert!(!may_be_overloads("c:@N@a@S@X", "c:@N@a@S@X"));
        assert_eq!(renamed_usr("c:@N@a@S@X@F@X#I#"), "c:@N@a@S@X");
        for (usr, owner) in [
            ("c:@N@a@N@b@F@f#&1$@N@z@S@D#", "b"),
            ("c:@N@a@FT@>1#Tf#t0.0#I#", "a"),
            ("c:@N@a@ST>1#T@Box", "a"),
            ("c:x.hpp@N@a@T@Alias", "a"),
            ("c:@S@Base@F@m#I#", "Base"),
            ("c:@N@a@counter", "a"),
            ("c:@F@f#I#", ""),
            ("c:@S@X", ""),
        ] {
            assert_eq!(owner_name(usr), owner, "{usr}");
        }
        assert_eq!(renamed_usr("c:@N@a@S@X@F@~X#"), "c:@N@a@S@X");
        assert_eq!(renamed_usr("c:@N@a@S@X@F@get#1"), "c:@N@a@S@X@F@get#1");
    }

    #[test]
    fn free_memory_limits_the_files_parsed_at_once() {
        assert_eq!(
            free_mb("MemTotal: 9 kB\nMemAvailable:    2097152 kB\nBuffers: 1 kB\n"),
            Some(2048)
        );
        assert_eq!(free_mb("MemTotal: 9 kB\n"), None);
        assert!((1..=MAX_WORKERS).contains(&worker_count()));
    }
}
