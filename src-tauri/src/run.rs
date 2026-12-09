use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

#[cfg(windows)]
use std::os::windows::process::CommandExt;

/// What a project runs in its run pane, and when. Both fields are optional:
/// with neither set, a repo with an Aspire AppHost gets `aspire run` behind a
/// button and any other repo gets nothing.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct RunConfig {
    /// None is the default: a button when there's a command to run. Otherwise
    /// `auto` starts it when the tab is first looked at, `off` hides it.
    pub mode: Option<String>,
    /// None uses whatever detection found.
    pub command: Option<String>,
}

/// Folders that never hold an AppHost but can hold a great many files.
const SKIP: &[&str] = &[
    ".git", ".vs", ".idea", "node_modules", "bin", "obj", "dist", "target", "packages",
];

/// Deep enough for `src/Foo.AppHost/Foo.AppHost.csproj`, shallow enough that
/// a large repo answers instantly.
const MAX_DEPTH: usize = 3;

fn is_apphost(path: &Path) -> bool {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    if name == "apphost.cs" || name == "apphost.ts" || name.ends_with(".apphost.csproj") {
        return true;
    }
    // An AppHost project that doesn't follow the naming convention still says
    // what it is in its SDK.
    name.ends_with(".csproj")
        && fs::read_to_string(path)
            .map(|raw| raw.contains("Aspire.AppHost.Sdk") || raw.contains("<IsAspireHost>true"))
            .unwrap_or(false)
}

fn find_apphost(dir: &Path, depth: usize) -> bool {
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    let mut subdirs = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            let name = entry.file_name().to_string_lossy().to_lowercase();
            if depth < MAX_DEPTH && !SKIP.contains(&name.as_str()) {
                subdirs.push(path);
            }
        } else if is_apphost(&path) {
            return true;
        }
    }
    subdirs.into_iter().any(|sub| find_apphost(&sub, depth + 1))
}

/// The command a project would run by default, if it has an obvious one.
/// `async` so a slow disk doesn't stall the window.
#[tauri::command(async)]
pub fn run_detect(path: String) -> Option<String> {
    find_apphost(Path::new(&path), 0).then(|| "aspire run".to_string())
}

/// A running AppHost, as `aspire ps` describes it, plus which worktree of
/// the project it's running from.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunningAppHost {
    pub app_host_path: String,
    #[serde(default)]
    pub app_host_pid: Option<u32>,
    #[serde(default)]
    pub dashboard_url: Option<String>,
    #[serde(default)]
    pub status: Option<String>,
    /// The linked worktree it runs from, or None for the project's own
    /// checkout.
    #[serde(default)]
    pub worktree: Option<String>,
    /// That worktree's branch, when it has one checked out.
    #[serde(default)]
    pub branch: Option<String>,
}

/// A running AppHost that belongs to no open project or worktree: usually a
/// killed agent's leftovers, still holding containers and ports.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StrayAppHost {
    pub app_host_path: String,
    /// The AppHost process, for when `aspire stop` can't help: it refuses an
    /// apphost path that no longer exists.
    pub app_host_pid: Option<u32>,
    pub dashboard_url: Option<String>,
    pub status: Option<String>,
    /// The apphost's folder no longer exists — a deleted worktree's app.
    pub missing: bool,
}

/// What `aspire ps` makes of the machine: each open project's AppHosts, and
/// the strays that belong to none of them.
#[derive(Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AspireRunning {
    pub by_project: HashMap<String, Vec<RunningAppHost>>,
    pub strays: Vec<StrayAppHost>,
}

/// Keeps the aspire CLI from flashing a console window on every poll.
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// A linked worktree, as `git worktree list --porcelain` describes it.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Worktree {
    path: String,
    branch: Option<String>,
    /// `git worktree lock`ed: whoever locked it wants it kept.
    #[serde(skip)]
    locked: bool,
}

/// Every worktree git knows for the repo at `dir`, wherever the tool that
/// made it put it: Claude Code's `.claude/worktrees`, T3 Code's `~/.t3`, a
/// sibling folder from VS Code. Ones whose folder has gone are left out.
fn worktrees(dir: &str) -> Vec<Worktree> {
    let mut cmd = Command::new("git");
    cmd.current_dir(dir).args(["worktree", "list", "--porcelain"]);
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    let Ok(out) = cmd.output() else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    String::from_utf8_lossy(&out.stdout)
        .replace("\r\n", "\n")
        .split("\n\n")
        .filter_map(|block| {
            let mut path = None;
            let mut branch = None;
            let mut locked = false;
            for line in block.lines() {
                if let Some(p) = line.strip_prefix("worktree ") {
                    path = Some(p.to_string());
                } else if let Some(b) = line.strip_prefix("branch ") {
                    branch = Some(b.strip_prefix("refs/heads/").unwrap_or(b).to_string());
                } else if line.starts_with("locked") {
                    locked = true;
                } else if line.starts_with("prunable") || line == "bare" {
                    return None;
                }
            }
            Some(Worktree { path: path?, branch, locked })
        })
        .collect()
}

fn aspire(args: &[&str]) -> Result<String, String> {
    let mut cmd = Command::new("aspire");
    cmd.args(args).args(["--nologo", "--non-interactive"]);
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    let out = cmd.output().map_err(|e| format!("aspire: {e}"))?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
    }
    Ok(String::from_utf8_lossy(&out.stdout).to_string())
}

/// Resolves junctions and casing, so `C:\git\Job` (a junction) and the
/// `D:\git\Job` that `aspire ps` reports compare equal.
fn canonical(path: &str) -> Option<PathBuf> {
    fs::canonicalize(path).ok()
}

/// A folder a running AppHost could belong to: an open project's own
/// checkout, or one of its linked worktrees.
struct Root {
    canonical: PathBuf,
    project: String,
    worktree: Option<Worktree>,
}

fn read_running(paths: Vec<String>) -> Result<AspireRunning, String> {
    let raw = aspire(&["ps", "--format", "Json"])?;
    // The banner and notices go to stderr, but be forgiving of anything that
    // lands ahead of the JSON.
    let json = raw.find('[').map(|i| &raw[i..]).unwrap_or("[]");
    let hosts: Vec<RunningAppHost> = serde_json::from_str(json).map_err(|e| e.to_string())?;
    if hosts.is_empty() {
        return Ok(AspireRunning::default());
    }

    // The projects themselves first, so a worktree that is also open as a
    // project of its own counts as that project's checkout.
    let mut roots: Vec<Root> = paths
        .iter()
        .filter_map(|path| {
            Some(Root { canonical: canonical(path)?, project: path.clone(), worktree: None })
        })
        .collect();
    for path in &paths {
        for tree in worktrees(path) {
            let Some(canonical) = canonical(&tree.path) else { continue };
            if roots.iter().any(|r| r.canonical == canonical) {
                continue;
            }
            roots.push(Root { canonical, project: path.clone(), worktree: Some(tree) });
        }
    }

    Ok(assign(hosts, &roots))
}

/// Credits each AppHost to the most specific folder it sits under, so one in
/// a worktree nested inside the repo, as Claude Code makes them, counts as
/// the worktree's rather than the repo's own. The ones under no folder at
/// all — a deleted worktree's app, or a repo that isn't open — come back as
/// strays rather than being dropped: they're exactly the leftovers a killed
/// agent runs up, and invisible is how they survive for days.
fn assign(hosts: Vec<RunningAppHost>, roots: &[Root]) -> AspireRunning {
    let mut running: HashMap<String, Vec<RunningAppHost>> = HashMap::new();
    let mut strays = Vec::new();
    let mut stray = |host: RunningAppHost| {
        // Checked directly rather than inferred from the canonicalize failure
        // below: access denied or a broken junction isn't "folder deleted".
        let missing = !Path::new(&host.app_host_path).exists();
        strays.push(StrayAppHost {
            app_host_path: host.app_host_path,
            app_host_pid: host.app_host_pid,
            dashboard_url: host.dashboard_url,
            status: host.status,
            missing,
        });
    };
    for mut host in hosts {
        // canonicalize fails when the path has gone, which an agent's removed
        // worktree has.
        let Some(at) = canonical(&host.app_host_path) else {
            stray(host);
            continue;
        };
        let Some(root) = roots
            .iter()
            .filter(|r| at.starts_with(&r.canonical))
            .max_by_key(|r| r.canonical.components().count())
        else {
            stray(host);
            continue;
        };
        if let Some(tree) = &root.worktree {
            host.worktree = Some(tree.path.clone());
            host.branch = tree.branch.clone();
        }
        running.entry(root.project.clone()).or_default().push(host);
    }
    AspireRunning { by_project: running, strays }
}

/// The project's other worktrees, the ones somewhere to run besides its own
/// checkout. `async` so a slow git doesn't stall the window.
#[tauri::command(async)]
pub fn worktrees_list(path: String) -> Vec<Worktree> {
    let own = canonical(&path);
    worktrees(&path)
        .into_iter()
        .filter(|tree| own.is_none() || canonical(&tree.path) != own)
        .collect()
}

fn git(dir: &str, args: &[&str]) -> Result<String, String> {
    let mut cmd = Command::new("git");
    cmd.current_dir(dir).args(args);
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    let out = cmd.output().map_err(|e| format!("git: {e}"))?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// What cleanup makes of a worktree: whether removing it would lose
/// anything, and how long it has sat untouched.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorktreeSurvey {
    path: String,
    branch: Option<String>,
    /// Why it has to stay, or None when nothing would be lost by removing it.
    kept: Option<String>,
    /// Seconds since anything was checked out or committed there.
    idle_secs: Option<u64>,
}

/// Uncommitted or untracked files, and commits that are on neither a remote
/// nor the main checkout, are what removing a worktree would lose. Ignored
/// files (`node_modules`, `bin`) aren't anyone's work.
fn survey(tree: &Worktree, main_head: &str) -> WorktreeSurvey {
    let kept = if tree.locked {
        Some("locked".to_string())
    } else {
        match git(&tree.path, &["status", "--porcelain"]) {
            Err(e) => Some(e),
            Ok(s) if !s.is_empty() => {
                let n = s.lines().count();
                Some(format!("{n} uncommitted file{}", if n == 1 { "" } else { "s" }))
            }
            Ok(_) => {
                let mut args = vec!["rev-list", "--count", "HEAD", "--not", "--remotes"];
                if !main_head.is_empty() {
                    args.push(main_head);
                }
                match git(&tree.path, &args).map(|n| n.parse::<u32>().unwrap_or(0)) {
                    Err(e) => Some(e),
                    Ok(0) => None,
                    Ok(n) => Some(format!("{n} commit{} not pushed", if n == 1 { "" } else { "s" })),
                }
            }
        }
    };
    // A worktree's own HEAD reflog moves on every checkout and commit there,
    // and, unlike the index, isn't touched by the `git status` above.
    let idle_secs = git(&tree.path, &["rev-parse", "--absolute-git-dir"]).ok().and_then(|dir| {
        let dir = PathBuf::from(dir);
        let modified = fs::metadata(dir.join("logs").join("HEAD"))
            .or_else(|_| fs::metadata(dir.join("HEAD")))
            .and_then(|m| m.modified())
            .ok()?;
        modified.elapsed().ok().map(|d| d.as_secs())
    });
    WorktreeSurvey { path: tree.path.clone(), branch: tree.branch.clone(), kept, idle_secs }
}

/// Every other worktree of the project, and whether it's safe to remove. A
/// git call or three each, so they run side by side.
#[tauri::command(async)]
pub fn worktrees_survey(path: String) -> Vec<WorktreeSurvey> {
    let main_head = git(&path, &["rev-parse", "HEAD"]).unwrap_or_default();
    let main_head = main_head.as_str();
    let trees = worktrees_list(path);
    std::thread::scope(|s| {
        let handles: Vec<_> =
            trees.iter().map(|tree| s.spawn(move || survey(tree, main_head))).collect();
        handles.into_iter().filter_map(|h| h.join().ok()).collect()
    })
}

/// Removes these worktrees of the project, and each one's branch where git
/// agrees it's merged, then prunes any whose folder had already gone.
/// Never `--force`: git itself refuses a worktree with changes in it, so a
/// file written since the survey is still safe. Returns what failed.
#[tauri::command(async)]
pub fn worktrees_remove(path: String, trees: Vec<String>) -> Vec<String> {
    let known = worktrees(&path);
    let checked_out: Vec<String> = known.iter().filter_map(|t| t.branch.clone()).collect();
    let mut failed = Vec::new();
    for tree in trees {
        let Some(found) = known.iter().find(|t| t.path == tree) else {
            failed.push(format!("{tree}: not a worktree of this repository"));
            continue;
        };
        if let Err(e) = git(&path, &["worktree", "remove", &tree]) {
            failed.push(format!("{tree}: {e}"));
            continue;
        }
        let Some(branch) = &found.branch else { continue };
        // GitButler's own branches are its business, and a branch still
        // checked out elsewhere isn't done with.
        let elsewhere = checked_out.iter().filter(|b| *b == branch).count() > 1;
        if branch.starts_with("gitbutler/") || elsewhere {
            continue;
        }
        // `-d`, not `-D`: an unmerged branch stays, which is the point.
        let _ = git(&path, &["branch", "-d", branch]);
    }
    let _ = git(&path, &["worktree", "prune"]);
    failed
}

/// The AppHosts running under each of these project directories or their
/// worktrees, by whoever started them: our own run pane, `aspire start` from
/// an agent, anything.
/// One `aspire ps` answers for every project, and it takes a second or two,
/// so it runs off the main thread.
#[tauri::command]
pub async fn aspire_running(paths: Vec<String>) -> Result<AspireRunning, String> {
    tauri::async_runtime::spawn_blocking(move || read_running(paths))
        .await
        .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn aspire_stop(app_host_path: String) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        aspire(&["stop", "--apphost", &app_host_path]).map(|_| ())
    })
    .await
    .map_err(|e| e.to_string())?
}

/// The fallback for a stray whose apphost folder is gone: `aspire stop`
/// refuses a path that doesn't exist, so the process tree is all that's left
/// to act on. Containers survive this; PodmanJanitor collects them once the
/// creator process is dead.
#[tauri::command]
pub async fn aspire_kill(pid: u32) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        #[cfg(windows)]
        let mut cmd = {
            let mut cmd = Command::new("taskkill");
            cmd.args(["/T", "/F", "/PID", &pid.to_string()]);
            cmd.creation_flags(CREATE_NO_WINDOW);
            cmd
        };
        #[cfg(not(windows))]
        let mut cmd = {
            let mut cmd = Command::new("kill");
            cmd.arg(pid.to_string());
            cmd
        };
        let out = cmd.output().map_err(|e| e.to_string())?;
        if !out.status.success() {
            return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
        }
        Ok(())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[cfg(test)]
mod tests {
    use super::*;

    fn host(path: &Path) -> RunningAppHost {
        RunningAppHost {
            app_host_path: path.to_string_lossy().into_owned(),
            app_host_pid: None,
            dashboard_url: None,
            status: None,
            worktree: None,
            branch: None,
        }
    }

    fn root(path: &Path, project: &Path, branch: Option<&str>) -> Root {
        Root {
            canonical: fs::canonicalize(path).unwrap(),
            project: project.to_string_lossy().into_owned(),
            worktree: branch.map(|b| Worktree {
                path: path.to_string_lossy().into_owned(),
                branch: Some(b.to_string()),
                locked: false,
            }),
        }
    }

    #[test]
    fn cleanup_removes_only_worktrees_with_nothing_to_lose() {
        let base = std::env::temp_dir().join(format!("butpicker-tidy-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let repo = base.join("repo");
        fs::create_dir_all(&repo).unwrap();
        let r = repo.to_string_lossy().into_owned();
        let run = |dir: &str, args: &[&str]| git(dir, args).unwrap();
        run(&r, &["init", "-q", "-b", "main"]);
        run(&r, &["config", "user.email", "t@t"]);
        run(&r, &["config", "user.name", "t"]);
        fs::write(repo.join("a.txt"), "a").unwrap();
        run(&r, &["add", "."]);
        run(&r, &["commit", "-qm", "one"]);

        let tree = |name: &str| {
            let p = base.join(name).to_string_lossy().replace('\\', "/");
            run(&r, &["worktree", "add", "-q", "-b", name, &p]);
            p
        };
        let (clean, dirty, ahead) = (tree("clean"), tree("dirty"), tree("ahead"));
        fs::write(Path::new(&dirty).join("new.txt"), "x").unwrap();
        fs::write(Path::new(&ahead).join("b.txt"), "b").unwrap();
        run(&ahead, &["add", "."]);
        run(&ahead, &["commit", "-qm", "two"]);

        let surveys = worktrees_survey(r.clone());
        let kept = |p: &str| {
            let canon = canonical(p);
            surveys.iter().find(|s| canonical(&s.path) == canon).unwrap().kept.clone()
        };
        assert_eq!(surveys.len(), 3);
        assert_eq!(kept(&clean), None);
        assert_eq!(kept(&dirty).as_deref(), Some("1 uncommitted file"));
        assert_eq!(kept(&ahead).as_deref(), Some("1 commit not pushed"));

        // Even asked to, git won't remove the dirty one.
        let listed = |p: &str| {
            worktrees(&r).into_iter().find(|t| canonical(&t.path) == canonical(p)).unwrap().path
        };
        let failed = worktrees_remove(r.clone(), vec![listed(&clean), listed(&dirty)]);
        let left = worktrees_list(r.clone()).len();
        let clean_branch = git(&r, &["rev-parse", "--verify", "-q", "refs/heads/clean"]);
        let _ = fs::remove_dir_all(&base);

        assert_eq!(failed.len(), 1, "{failed:?}");
        assert!(failed[0].contains("dirty"));
        assert_eq!(left, 2);
        assert!(clean_branch.is_err(), "merged branch goes with its worktree");
    }

    #[test]
    fn worktrees_get_their_own_apphosts() {
        let base = std::env::temp_dir().join(format!("butpicker-run-{}", std::process::id()));
        let repo = base.join("repo");
        let nested = repo.join(".claude").join("worktrees").join("agent");
        let sibling = base.join("t3").join("repo-feature");
        for dir in [&repo, &nested, &sibling] {
            fs::create_dir_all(dir.join("App.AppHost")).unwrap();
        }
        let csproj = |dir: &Path| {
            let file = dir.join("App.AppHost").join("App.AppHost.csproj");
            fs::write(&file, "").unwrap();
            file
        };
        let (main, agent, feature) = (csproj(&repo), csproj(&nested), csproj(&sibling));

        let roots = vec![
            root(&repo, &repo, None),
            root(&nested, &repo, Some("agent-branch")),
            root(&sibling, &repo, Some("feature")),
        ];
        let running = assign(vec![host(&agent), host(&main), host(&feature)], &roots);
        let _ = fs::remove_dir_all(&base);

        assert!(running.strays.is_empty());
        let hosts = &running.by_project[&repo.to_string_lossy().into_owned()];
        let by_branch = |b: Option<&str>| {
            hosts.iter().find(|h| h.branch.as_deref() == b).map(|h| h.app_host_path.clone())
        };
        assert_eq!(hosts.len(), 3);
        assert_eq!(by_branch(None), Some(main.to_string_lossy().into_owned()));
        assert_eq!(by_branch(Some("agent-branch")), Some(agent.to_string_lossy().into_owned()));
        assert_eq!(by_branch(Some("feature")), Some(feature.to_string_lossy().into_owned()));
    }

    #[test]
    fn unmatched_apphosts_come_back_as_strays() {
        let base = std::env::temp_dir().join(format!("butpicker-stray-{}", std::process::id()));
        let repo = base.join("repo");
        let elsewhere = base.join("other").join("App.AppHost");
        fs::create_dir_all(repo.join("App.AppHost")).unwrap();
        fs::create_dir_all(&elsewhere).unwrap();
        let owned = repo.join("App.AppHost").join("App.AppHost.csproj");
        let outside = elsewhere.join("App.AppHost.csproj");
        for file in [&owned, &outside] {
            fs::write(file, "").unwrap();
        }
        let gone = base.join("deleted-worktree").join("App.AppHost.csproj");

        let roots = vec![root(&repo, &repo, None)];
        let running = assign(vec![host(&owned), host(&outside), host(&gone)], &roots);
        let _ = fs::remove_dir_all(&base);

        assert_eq!(running.by_project[&repo.to_string_lossy().into_owned()].len(), 1);
        assert_eq!(running.strays.len(), 2);
        let missing = |p: &Path| {
            running
                .strays
                .iter()
                .find(|s| s.app_host_path == p.to_string_lossy())
                .map(|s| s.missing)
        };
        assert_eq!(missing(&outside), Some(false), "exists but matches no open project");
        assert_eq!(missing(&gone), Some(true), "its worktree has been deleted");
    }
}
