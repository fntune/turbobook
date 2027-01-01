//! Python 3.12+ interpreter discovery and bounded probing.

use crate::process::{ChildWaitError, run_child_with_deadline, timeout_error};
use anyhow::{Context, Result, bail, ensure};
use std::{
    collections::HashSet,
    ffi::OsStr,
    fs,
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiscoveredPython {
    pub path: PathBuf,
    pub version: String,
    pub label: String,
}

fn resolve_relative(path: &Path, base: &Path) -> Result<PathBuf> {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        base.join(path)
    };
    Ok(std::path::absolute(joined)?)
}

fn parse_version_tuple(raw: &str) -> Option<(u32, u32, u32)> {
    let mut parts = raw.split('.');
    let major: u32 = parts.next()?.parse().ok()?;
    let minor: u32 = parts.next()?.parse().ok()?;
    let patch: u32 = match parts.next() {
        Some(part) => part.parse().ok()?,
        None => 0,
    };
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

fn parse_embedded_python_version(name: &str) -> Option<(u32, u32, u32)> {
    if let Some(version) = parse_version_tuple(name) {
        return Some(version);
    }
    for segment in name.split(['-', '_']) {
        if let Some(version) = parse_version_tuple(segment) {
            return Some(version);
        }
    }
    None
}

fn is_system_bin(dir: &Path) -> bool {
    dir == Path::new("/usr/bin") || dir == Path::new("/bin")
}

fn push_candidate(out: &mut Vec<PathBuf>, seen: &mut HashSet<PathBuf>, candidate: PathBuf) {
    if candidate.is_file() && seen.insert(candidate.clone()) {
        out.push(candidate);
    }
}

fn push_versioned_bins(out: &mut Vec<PathBuf>, seen: &mut HashSet<PathBuf>, dir: &Path) {
    push_candidate(out, seen, dir.join("python3"));
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut versioned: Vec<(u32, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let Some(rest) = name.strip_prefix("python3.") else {
            continue;
        };
        if !rest.is_empty()
            && rest.bytes().all(|b| b.is_ascii_digit())
            && let Ok(minor) = rest.parse::<u32>()
            && minor >= 12
        {
            versioned.push((minor, entry.path()));
        }
    }
    versioned.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    for (_, path) in versioned {
        push_candidate(out, seen, path);
    }
}

type VersionedEntry = (Option<(u32, u32, u32)>, String, PathBuf);

fn push_versioned_subdirs(
    out: &mut Vec<PathBuf>,
    seen: &mut HashSet<PathBuf>,
    root: &Path,
    rel_python: &str,
) {
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    let mut found: Vec<VersionedEntry> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name == "Current" || name.starts_with('.') {
            continue;
        }
        let version = parse_embedded_python_version(&name);
        if let Some((major, minor, _)) = version
            && (major < 3 || (major == 3 && minor < 12))
        {
            continue;
        }
        let candidate = entry.path().join(rel_python);
        if candidate.is_file() {
            found.push((version, name, candidate));
        }
    }
    found.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| b.1.cmp(&a.1))
            .then_with(|| a.2.cmp(&b.2))
    });
    for (_, _, candidate) in found {
        push_candidate(out, seen, candidate);
    }
}

pub(crate) fn python_candidates_with_env(
    cwd: &Path,
    virtual_env: Option<&Path>,
    path_var: Option<&OsStr>,
    home: Option<&Path>,
) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();

    if let Some(venv) = virtual_env {
        push_candidate(&mut out, &mut seen, venv.join("bin/python"));
        push_candidate(&mut out, &mut seen, venv.join("bin/python3"));
    }

    // Check project virtualenvs at cwd first, then walk up parent project folders.
    for (depth, dir) in cwd.ancestors().enumerate() {
        if depth > 0
            && (dir == Path::new("/")
                || dir == Path::new("/tmp")
                || dir == Path::new("/private/tmp")
                || home.is_some_and(|h| dir == h))
        {
            break;
        }
        for venv_dir in [".venv", "venv"] {
            push_candidate(&mut out, &mut seen, dir.join(venv_dir).join("bin/python"));
            push_candidate(&mut out, &mut seen, dir.join(venv_dir).join("bin/python3"));
        }
    }

    let mut deferred_system = Vec::new();
    if let Some(path) = path_var {
        for directory in std::env::split_paths(path) {
            if is_system_bin(&directory) {
                deferred_system.push(directory);
                continue;
            }
            for name in ["python3", "python"] {
                push_candidate(&mut out, &mut seen, directory.join(name));
            }
        }
    }

    // Well-known macOS & Unix Python locations (essential when launched from Finder/Spotlight
    // with minimal PATH=/usr/bin:/bin:/usr/sbin:/sbin).
    if let Some(home) = home {
        for rel in [
            ".pyenv/shims/python3",
            ".local/share/mise/shims/python3",
            ".mise/shims/python3",
            ".asdf/shims/python3",
        ] {
            push_candidate(&mut out, &mut seen, home.join(rel));
        }
    }

    for dir in [Path::new("/opt/homebrew/bin"), Path::new("/usr/local/bin")] {
        push_versioned_bins(&mut out, &mut seen, dir);
    }
    if let Some(home) = home {
        push_versioned_bins(&mut out, &mut seen, &home.join(".local/bin"));
        push_versioned_subdirs(
            &mut out,
            &mut seen,
            &home.join(".pyenv/versions"),
            "bin/python3",
        );
        push_versioned_subdirs(
            &mut out,
            &mut seen,
            &home.join(".local/share/uv/python"),
            "bin/python3",
        );
        push_versioned_subdirs(
            &mut out,
            &mut seen,
            &home.join("Library/Application Support/uv/python"),
            "bin/python3",
        );
    }

    push_versioned_subdirs(
        &mut out,
        &mut seen,
        Path::new("/Library/Frameworks/Python.framework/Versions"),
        "bin/python3",
    );

    if let Some(home) = home {
        for rel in [
            "miniforge3/bin/python3",
            "mambaforge/bin/python3",
            "miniconda3/bin/python3",
            "anaconda3/bin/python3",
            "micromamba/bin/python3",
        ] {
            push_candidate(&mut out, &mut seen, home.join(rel));
        }
    }
    for path in [
        "/opt/homebrew/Caskroom/miniforge/base/bin/python3",
        "/opt/homebrew/Caskroom/miniconda/base/bin/python3",
        "/opt/miniconda3/bin/python3",
        "/opt/anaconda3/bin/python3",
    ] {
        push_candidate(&mut out, &mut seen, PathBuf::from(path));
    }

    // System bins come last: avoids Apple's /usr/bin/python3 (3.9) shadowing Homebrew/pyenv/uv
    // on macOS while keeping Linux /usr/bin/python3 (3.12+) working seamlessly.
    if deferred_system.is_empty() {
        deferred_system.push(PathBuf::from("/usr/bin"));
    }
    for directory in deferred_system {
        for name in ["python3", "python"] {
            push_candidate(&mut out, &mut seen, directory.join(name));
        }
    }

    out
}

#[cfg(any(test, all(target_os = "macos", feature = "mac-app-store")))]
fn bundled_python(executable: &Path) -> Option<PathBuf> {
    let parent = executable.parent()?;
    let contents = parent.parent()?;
    if !contents.ends_with("Contents")
        || !(parent.ends_with("MacOS") || parent.ends_with("Helpers"))
    {
        return None;
    }
    Some(contents.join("Helpers/python3.13"))
}

fn python_candidates(cwd: &Path) -> Vec<PathBuf> {
    // A Store app must start with a working runtime even on a Mac without Python.
    #[cfg(all(target_os = "macos", feature = "mac-app-store"))]
    if let Ok(executable) = std::env::current_exe()
        && let Some(python) = bundled_python(&executable)
    {
        return vec![python];
    }
    let virtual_env = std::env::var_os("VIRTUAL_ENV").map(PathBuf::from);
    let path_var = std::env::var_os("PATH");
    let home = std::env::var_os("HOME").map(PathBuf::from);
    python_candidates_with_env(
        cwd,
        virtual_env.as_deref(),
        path_var.as_deref(),
        home.as_deref(),
    )
}

pub fn find_python_candidate(python: Option<&Path>, cwd: &Path) -> Option<PathBuf> {
    if let Some(python) = python {
        return resolve_relative(python, cwd).ok();
    }
    python_candidates(cwd).into_iter().next()
}

pub fn resolve_python(python: Option<&Path>, cwd: &Path) -> Result<PathBuf> {
    let (_, path) = resolve_python_with_version(python, cwd)?;
    Ok(path)
}

pub(crate) fn resolve_python_with_deadline(
    python: Option<&Path>,
    cwd: &Path,
    deadline: Instant,
) -> Result<PathBuf> {
    let (_, path) = resolve_python_with_version_deadline(python, cwd, deadline)?;
    Ok(path)
}

pub(crate) fn resolve_python_with_version(
    python: Option<&Path>,
    cwd: &Path,
) -> Result<(String, PathBuf)> {
    resolve_python_with_version_deadline(python, cwd, Instant::now() + Duration::from_secs(15))
}

pub(crate) fn resolve_python_with_version_deadline(
    python: Option<&Path>,
    cwd: &Path,
    deadline: Instant,
) -> Result<(String, PathBuf)> {
    if Instant::now() >= deadline {
        return Err(timeout_error("Python interpreter discovery timed out"));
    }
    if let Some(python) = python {
        return probe_python_with_deadline(&resolve_relative(python, cwd)?, cwd, deadline);
    }
    for candidate in python_candidates(cwd) {
        if Instant::now() >= deadline {
            return Err(timeout_error("Python interpreter discovery timed out"));
        }
        let per_probe = (Instant::now() + Duration::from_secs(5)).min(deadline);
        if let Ok(found) = probe_python_with_deadline(&candidate, cwd, per_probe) {
            return Ok(found);
        }
    }
    if Instant::now() >= deadline {
        return Err(timeout_error("Python interpreter discovery timed out"));
    }
    bail!(
        "Python 3.12 or later is required. Select an interpreter or activate a virtual environment."
    )
}

fn is_virtualenv_python(path: &Path) -> bool {
    path.parent()
        .and_then(Path::parent)
        .is_some_and(|env_root| env_root.join("pyvenv.cfg").is_file())
}

fn python_source_label(candidate: &Path, executable: &Path) -> String {
    if is_virtualenv_python(executable) {
        if let Some(name) = executable
            .parent()
            .and_then(Path::parent)
            .and_then(Path::file_name)
            .and_then(|value| value.to_str())
        {
            return name.to_owned();
        }
        return "venv".to_owned();
    }
    for path in [candidate, executable] {
        let s = path.to_string_lossy();
        if s.contains("/.pyenv/") {
            return "pyenv".to_owned();
        }
        if s.contains("/uv/python/") {
            return "uv".to_owned();
        }
        if s.contains("/opt/homebrew/") || s.contains("/usr/local/Cellar/") {
            return "Homebrew".to_owned();
        }
        if s.contains("miniforge")
            || s.contains("mambaforge")
            || s.contains("miniconda")
            || s.contains("anaconda")
            || s.contains("micromamba")
        {
            return "conda".to_owned();
        }
        if s.contains("/Library/Frameworks/Python.framework/") {
            return "Python.org".to_owned();
        }
        if s.contains("/mise/") || s.contains("/.mise/") {
            return "mise".to_owned();
        }
        if s.contains("/.asdf/") {
            return "asdf".to_owned();
        }
    }
    "system".to_owned()
}

fn probe_python(candidate: &Path, cwd: &Path) -> Result<(String, PathBuf)> {
    probe_python_with_deadline(candidate, cwd, Instant::now() + Duration::from_secs(5))
}

pub(crate) fn probe_python_with_deadline(
    candidate: &Path,
    cwd: &Path,
    deadline: Instant,
) -> Result<(String, PathBuf)> {
    if Instant::now() >= deadline {
        return Err(timeout_error(format!(
            "probing Python at {} timed out",
            candidate.display()
        )));
    }
    let mut child = Command::new(candidate)
        .args([
            "-c",
            "import sys; print(f'{sys.version_info.major}.{sys.version_info.minor}.{sys.version_info.micro}\\n{sys.executable}') if sys.version_info >= (3, 12) else sys.exit(1)",
        ])
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .with_context(|| format!("launch Python at {}", candidate.display()))?;
    let pgid = libc::pid_t::try_from(child.id()).ok();
    let output = match run_child_with_deadline(&mut child, pgid, None, deadline) {
        Ok(output) => output,
        Err(ChildWaitError::TimedOut) => {
            return Err(timeout_error(format!(
                "probing Python at {} timed out",
                candidate.display()
            )));
        }
        Err(ChildWaitError::Io(err)) => return Err(err),
    };
    ensure!(
        output.status.success(),
        "{} must be Python 3.12 or later",
        candidate.display()
    );
    let stdout = std::str::from_utf8(&output.stdout)?;
    let mut lines = stdout.lines();
    let version = lines.next().unwrap_or("").trim().to_owned();
    let path = PathBuf::from(lines.next().unwrap_or("").trim());
    ensure!(
        !version.is_empty() && path.is_absolute() && path.is_file(),
        "{} did not report a usable interpreter",
        candidate.display()
    );
    Ok((version, path))
}

pub fn discover_pythons(cwd: &Path) -> Vec<DiscoveredPython> {
    const MAX_DISCOVERED: usize = 8;
    const MAX_PROBES: usize = 24;

    let mut discovered = Vec::new();
    let mut seen_keys = HashSet::new();
    for candidate in python_candidates(cwd).into_iter().take(MAX_PROBES) {
        if discovered.len() >= MAX_DISCOVERED {
            break;
        }
        let Ok((version, executable)) = probe_python(&candidate, cwd) else {
            continue;
        };
        let dedup_key = if is_virtualenv_python(&executable) {
            executable.clone()
        } else {
            fs::canonicalize(&executable).unwrap_or_else(|_| executable.clone())
        };
        if !seen_keys.insert(dedup_key) {
            continue;
        }
        let label = python_source_label(&candidate, &executable);
        discovered.push(DiscoveredPython {
            path: executable,
            version,
            label,
        });
    }
    discovered
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn store_processes_share_the_bundled_interpreter() {
        let contents = Path::new("/Applications/Turbobook.app/Contents");
        for binary in ["MacOS/Turbobook", "Helpers/turbobook"] {
            assert_eq!(
                bundled_python(&contents.join(binary)),
                Some(contents.join("Helpers/python3.13"))
            );
        }
        assert_eq!(bundled_python(Path::new("/usr/bin/turbobook")), None);
    }

    #[test]
    fn find_python_candidate_prefers_explicit_and_local_venv_without_spawning() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let explicit = dir.path().join("custom-py");
        assert_eq!(
            find_python_candidate(Some(&explicit), dir.path()),
            Some(std::path::absolute(&explicit)?)
        );
        assert_eq!(
            find_python_candidate(Some(Path::new("rel/python")), dir.path()),
            Some(std::path::absolute(dir.path().join("rel/python"))?)
        );
        let venv_python = dir.path().join(".venv/bin/python");
        fs::create_dir_all(venv_python.parent().unwrap())?;
        fs::write(&venv_python, b"not even executable")?;
        if std::env::var_os("VIRTUAL_ENV").is_none() {
            assert_eq!(find_python_candidate(None, dir.path()), Some(venv_python));
        }
        Ok(())
    }

    #[test]
    fn python_candidates_discovers_ancestor_venv_and_gui_locations_ahead_of_system_bin()
    -> Result<()> {
        let fake_home = tempfile::tempdir()?;
        let project = fake_home.path().join("work/project");
        let nested = project.join("notebooks");
        fs::create_dir_all(&nested)?;

        let ancestor_venv = project.join(".venv/bin/python");
        fs::create_dir_all(ancestor_venv.parent().unwrap())?;
        fs::write(&ancestor_venv, b"")?;

        let candidates = python_candidates_with_env(
            &nested,
            None,
            Some(OsStr::new("/usr/bin:/bin:/usr/sbin:/sbin")),
            Some(fake_home.path()),
        );
        assert_eq!(candidates.first(), Some(&ancestor_venv));

        let outside = tempfile::tempdir()?;
        let pyenv_shim = fake_home.path().join(".pyenv/shims/python3");
        let pyenv_old = fake_home.path().join(".pyenv/versions/3.11.9/bin/python3");
        let pyenv_new = fake_home.path().join(".pyenv/versions/3.13.7/bin/python3");
        let uv_old = fake_home
            .path()
            .join(".local/share/uv/python/cpython-3.11.15-macos-aarch64-none/bin/python3");
        let uv_new = fake_home
            .path()
            .join(".local/share/uv/python/cpython-3.12.12-macos-aarch64-none/bin/python3");
        let local_py314 = fake_home.path().join(".local/bin/python3.14");
        let local_config = fake_home.path().join(".local/bin/python3.14-config");
        for path in [
            &pyenv_shim,
            &pyenv_old,
            &pyenv_new,
            &uv_old,
            &uv_new,
            &local_py314,
            &local_config,
        ] {
            fs::create_dir_all(path.parent().unwrap())?;
            fs::write(path, b"")?;
        }

        let gui_candidates = python_candidates_with_env(
            outside.path(),
            None,
            Some(OsStr::new("/usr/bin:/bin:/usr/sbin:/sbin")),
            Some(fake_home.path()),
        );
        assert_eq!(gui_candidates.first(), Some(&pyenv_shim));
        assert!(gui_candidates.contains(&local_py314));
        assert!(gui_candidates.contains(&pyenv_new));
        assert!(gui_candidates.contains(&uv_new));
        assert!(!gui_candidates.contains(&pyenv_old));
        assert!(!gui_candidates.contains(&uv_old));
        assert!(!gui_candidates.contains(&local_config));
        if let Some(sys_pos) = gui_candidates
            .iter()
            .position(|p| p == Path::new("/usr/bin/python3"))
        {
            let pyenv_pos = gui_candidates
                .iter()
                .position(|p| p == &pyenv_shim)
                .unwrap();
            assert!(pyenv_pos < sys_pos);
        }
        Ok(())
    }

    #[test]
    fn probe_python_timeout_returns_promptly_when_setsid_descendant_holds_stdout_open() -> Result<()>
    {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir()?;
        let pid_file = dir.path().join("probe_detached.pid");
        let real_py = resolve_python(None, dir.path())?;
        let wrapper = dir.path().join("setsid-python-probe");
        let script = format!(
            "#!/bin/sh\nexec \"{}\" -c \"\nimport subprocess, sys, time\n\
             p = subprocess.Popen([sys.executable, '-c', 'import time; time.sleep(30)'], \
             start_new_session=True, stdin=subprocess.DEVNULL, stdout=sys.stdout, stderr=subprocess.DEVNULL)\n\
             open(r'{}', 'w').write(str(p.pid))\n\
             time.sleep(30)\n\"\n",
            real_py.display(),
            pid_file.display()
        );
        fs::write(&wrapper, script)?;
        fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o700))?;

        let start = Instant::now();
        let err = probe_python_with_deadline(
            &wrapper,
            dir.path(),
            Instant::now() + Duration::from_millis(180),
        )
        .unwrap_err();
        let elapsed = start.elapsed();

        if let Ok(pid_text) = fs::read_to_string(&pid_file)
            && let Ok(pid) = pid_text.trim().parse::<libc::pid_t>()
            && pid > 0
        {
            unsafe {
                libc::kill(pid, libc::SIGKILL);
            }
        }

        assert!(crate::process::is_timeout_error(&err));
        assert!(err.to_string().contains("timed out"), "{err}");
        assert!(
            elapsed < Duration::from_secs(2),
            "detached setsid() descendant blocked probe_python_with_deadline for {elapsed:?}"
        );
        Ok(())
    }
}
