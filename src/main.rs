use std::env;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};

const VERSION: &str = env!("CARGO_PKG_VERSION");
const USAGE: &str = "\
gw - go worktree

Usage:
  gw <branch>
  gw --help
  gw --version

Resolves an exact local branch to its Git worktree path. If the branch is not
checked out in any worktree, gw switches the primary worktree to that branch and
prints the primary worktree path.
";

fn main() {
    let cwd = match env::current_dir() {
        Ok(cwd) => cwd,
        Err(error) => {
            eprintln!("gw: failed to read current directory: {error}");
            std::process::exit(1);
        }
    };

    let exit_code = run_cli(
        env::args_os().collect(),
        &cwd,
        &mut io::stdout(),
        &mut io::stderr(),
    );
    std::process::exit(exit_code);
}

fn run_cli(args: Vec<OsString>, cwd: &Path, stdout: &mut dyn Write, stderr: &mut dyn Write) -> i32 {
    match try_run_cli(args, cwd, stdout) {
        Ok(()) => 0,
        Err(error) => {
            let _ = writeln!(stderr, "gw: {error}");
            1
        }
    }
}

fn try_run_cli(args: Vec<OsString>, cwd: &Path, stdout: &mut dyn Write) -> Result<(), GwError> {
    match parse_args(args)? {
        CliCommand::Help => {
            write!(stdout, "{USAGE}")?;
        }
        CliCommand::Version => {
            writeln!(stdout, "gw {VERSION}")?;
        }
        CliCommand::Go { branch } => {
            let destination = resolve_destination(cwd, &branch)?;
            writeln!(stdout, "{}", destination.display())?;
        }
    }

    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
enum CliCommand {
    Help,
    Version,
    Go { branch: String },
}

fn parse_args(args: Vec<OsString>) -> Result<CliCommand, GwError> {
    let mut args = args.into_iter();
    let _program = args.next();
    let rest = args.collect::<Vec<_>>();

    match rest.as_slice() {
        [] => Ok(CliCommand::Help),
        [arg] if arg == OsStr::new("-h") || arg == OsStr::new("--help") => Ok(CliCommand::Help),
        [arg] if arg == OsStr::new("--version") => Ok(CliCommand::Version),
        [branch] => {
            let branch = branch
                .clone()
                .into_string()
                .map_err(|_| GwError::new("branch names must be valid UTF-8"))?;

            if branch.is_empty() {
                return Err(GwError::new("branch name cannot be empty"));
            }

            Ok(CliCommand::Go { branch })
        }
        _ => Err(GwError::new(
            "expected exactly one branch argument; run `gw --help` for usage",
        )),
    }
}

fn resolve_destination(cwd: &Path, branch: &str) -> Result<PathBuf, GwError> {
    ensure_inside_git_worktree(cwd)?;

    if !branch_exists(cwd, branch)? {
        return Err(GwError::new(format!("local branch not found: {branch}")));
    }

    let worktrees = list_worktrees(cwd)?;
    let primary = worktrees
        .first()
        .ok_or_else(|| GwError::new("git did not report any worktrees"))?
        .path
        .clone();

    if let Some(worktree) = worktrees
        .iter()
        .find(|worktree| worktree.branch.as_deref() == Some(branch))
    {
        return Ok(worktree.path.clone());
    }

    git_success(
        &primary,
        [OsStr::new("switch"), OsStr::new("--"), OsStr::new(branch)],
    )?;
    Ok(primary)
}

fn ensure_inside_git_worktree(cwd: &Path) -> Result<(), GwError> {
    let output = git_success(
        cwd,
        [OsStr::new("rev-parse"), OsStr::new("--is-inside-work-tree")],
    )
    .map_err(|_| GwError::new("must be run inside a Git worktree"))?;

    if String::from_utf8_lossy(&output).trim() == "true" {
        Ok(())
    } else {
        Err(GwError::new("must be run inside a Git worktree"))
    }
}

fn branch_exists(cwd: &Path, branch: &str) -> Result<bool, GwError> {
    let ref_name = format!("refs/heads/{branch}");
    let output = git_output(
        cwd,
        [
            OsStr::new("show-ref"),
            OsStr::new("--verify"),
            OsStr::new("--quiet"),
            OsStr::new(&ref_name),
        ],
    )?;

    Ok(output.status.success())
}

fn list_worktrees(cwd: &Path) -> Result<Vec<Worktree>, GwError> {
    let output = git_success(
        cwd,
        [
            OsStr::new("worktree"),
            OsStr::new("list"),
            OsStr::new("--porcelain"),
            OsStr::new("-z"),
        ],
    )?;

    parse_worktree_list_z(&output)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Worktree {
    path: PathBuf,
    branch: Option<String>,
}

fn parse_worktree_list_z(output: &[u8]) -> Result<Vec<Worktree>, GwError> {
    let mut worktrees = Vec::new();
    let mut current: Option<Worktree> = None;

    for field in output.split(|byte| *byte == 0) {
        if field.is_empty() {
            if let Some(worktree) = current.take() {
                worktrees.push(worktree);
            }
            continue;
        }

        if let Some(path) = field.strip_prefix(b"worktree ") {
            if let Some(worktree) = current.take() {
                worktrees.push(worktree);
            }

            current = Some(Worktree {
                path: path_from_bytes(path),
                branch: None,
            });
            continue;
        }

        if let Some(branch) = field.strip_prefix(b"branch refs/heads/")
            && let Some(worktree) = current.as_mut()
        {
            worktree.branch = Some(String::from_utf8_lossy(branch).into_owned());
        }
    }

    if let Some(worktree) = current {
        worktrees.push(worktree);
    }

    if worktrees.is_empty() {
        return Err(GwError::new("could not parse `git worktree list` output"));
    }

    Ok(worktrees)
}

#[cfg(unix)]
fn path_from_bytes(bytes: &[u8]) -> PathBuf {
    use std::os::unix::ffi::OsStringExt;

    PathBuf::from(OsString::from_vec(bytes.to_vec()))
}

#[cfg(not(unix))]
fn path_from_bytes(bytes: &[u8]) -> PathBuf {
    PathBuf::from(String::from_utf8_lossy(bytes).into_owned())
}

fn git_success<I, S>(cwd: &Path, args: I) -> Result<Vec<u8>, GwError>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let output = git_output(cwd, args)?;
    if output.status.success() {
        Ok(output.stdout)
    } else {
        Err(GwError::git_failure(output))
    }
}

fn git_output<I, S>(cwd: &Path, args: I) -> Result<GitOutput, GwError>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let args = args
        .into_iter()
        .map(|arg| arg.as_ref().to_os_string())
        .collect::<Vec<_>>();
    let output = Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(&args)
        .output()?;

    Ok(GitOutput {
        command: format_git_command(&args),
        status: output.status,
        stdout: output.stdout,
        stderr: output.stderr,
    })
}

fn format_git_command(args: &[OsString]) -> String {
    let rendered_args = args
        .iter()
        .map(|arg| arg.to_string_lossy())
        .collect::<Vec<_>>()
        .join(" ");

    format!("git {rendered_args}")
}

#[derive(Debug)]
struct GitOutput {
    command: String,
    status: ExitStatus,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

#[derive(Debug)]
struct GwError {
    message: String,
}

impl GwError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }

    fn git_failure(output: GitOutput) -> Self {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stderr = stderr.trim();

        if stderr.is_empty() {
            Self::new(format!("{} failed with {}", output.command, output.status))
        } else {
            Self::new(format!(
                "{} failed with {}: {stderr}",
                output.command, output.status
            ))
        }
    }
}

impl fmt::Display for GwError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for GwError {}

impl From<io::Error> for GwError {
    fn from(error: io::Error) -> Self {
        Self::new(error.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::process;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    static NEXT_ID: AtomicUsize = AtomicUsize::new(0);

    #[test]
    fn parses_nul_separated_worktree_output() {
        let output = b"worktree /repo\0HEAD abc\0branch refs/heads/main\0\0worktree /repo-linked\0HEAD def\0branch refs/heads/feature/nfc-piece-rate-capture\0\0worktree /repo-detached\0HEAD ghi\0detached\0\0";

        let worktrees = parse_worktree_list_z(output).unwrap();

        assert_eq!(
            worktrees,
            vec![
                Worktree {
                    path: PathBuf::from("/repo"),
                    branch: Some("main".to_string())
                },
                Worktree {
                    path: PathBuf::from("/repo-linked"),
                    branch: Some("feature/nfc-piece-rate-capture".to_string())
                },
                Worktree {
                    path: PathBuf::from("/repo-detached"),
                    branch: None
                }
            ]
        );
    }

    #[test]
    fn resolves_branch_checked_out_in_primary_worktree() {
        let repo = TestRepo::init();

        let destination = resolve_destination(&repo.root, "main").unwrap();

        assert_eq!(destination, repo.root);
    }

    #[test]
    fn resolves_branch_checked_out_in_linked_worktree() {
        let repo = TestRepo::init();
        let linked = repo.path("linked");
        git(&repo.root, ["branch", "feature/nfc-piece-rate-capture"]);
        git_with_path(
            &repo.root,
            ["worktree", "add"],
            &linked,
            ["feature/nfc-piece-rate-capture"],
        );

        let destination =
            resolve_destination(&repo.root, "feature/nfc-piece-rate-capture").unwrap();

        assert_eq!(destination, linked);
    }

    #[test]
    fn switches_primary_worktree_when_branch_has_no_worktree() {
        let repo = TestRepo::init();
        git(&repo.root, ["branch", "feature/no-worktree"]);

        let destination = resolve_destination(&repo.root, "feature/no-worktree").unwrap();

        assert_eq!(destination, repo.root);
        assert_eq!(
            git_stdout(&repo.root, ["branch", "--show-current"]),
            "feature/no-worktree"
        );
    }

    #[test]
    fn nested_cwd_resolves_to_worktree_root() {
        let repo = TestRepo::init();
        let nested = repo.root.join("app/models");
        fs::create_dir_all(&nested).unwrap();

        let destination = resolve_destination(&nested, "main").unwrap();

        assert_eq!(destination, repo.root);
    }

    #[test]
    fn unknown_branch_exits_nonzero_without_stdout() {
        let repo = TestRepo::init();
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let exit_code = run_cli(
            vec![OsString::from("gw"), OsString::from("feature/missing")],
            &repo.root,
            &mut stdout,
            &mut stderr,
        );

        assert_eq!(exit_code, 1);
        assert!(stdout.is_empty());
        assert!(
            String::from_utf8(stderr)
                .unwrap()
                .contains("local branch not found")
        );
    }

    struct TestRepo {
        sandbox: PathBuf,
        root: PathBuf,
    }

    impl TestRepo {
        fn init() -> Self {
            let sandbox = temp_dir();
            let root = sandbox.join("repo");

            let output = Command::new("git")
                .arg("init")
                .arg("-b")
                .arg("main")
                .arg(&root)
                .output()
                .unwrap();
            assert_success("git init", output.status, &output.stderr);

            git(&root, ["config", "user.name", "gw tests"]);
            git(&root, ["config", "user.email", "gw@example.invalid"]);
            git(&root, ["commit", "--allow-empty", "-m", "initial"]);

            Self { sandbox, root }
        }

        fn path(&self, name: &str) -> PathBuf {
            self.sandbox.join(name)
        }
    }

    impl Drop for TestRepo {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.sandbox);
        }
    }

    fn temp_dir() -> PathBuf {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = env::temp_dir().join(format!("gw-test-{}-{nanos}-{id}", process::id()));

        fs::create_dir_all(&path).unwrap();
        fs::canonicalize(path).unwrap()
    }

    fn git<const N: usize>(cwd: &Path, args: [&str; N]) {
        let output = Command::new("git")
            .arg("-C")
            .arg(cwd)
            .args(args)
            .output()
            .unwrap();

        assert_success(
            &format!("git {}", args.join(" ")),
            output.status,
            &output.stderr,
        );
    }

    fn git_stdout<const N: usize>(cwd: &Path, args: [&str; N]) -> String {
        let output = Command::new("git")
            .arg("-C")
            .arg(cwd)
            .args(args)
            .output()
            .unwrap();

        assert_success(
            &format!("git {}", args.join(" ")),
            output.status,
            &output.stderr,
        );
        String::from_utf8(output.stdout).unwrap().trim().to_string()
    }

    fn git_with_path<const B: usize, const A: usize>(
        cwd: &Path,
        before_path: [&str; B],
        path: &Path,
        after_path: [&str; A],
    ) {
        let output = Command::new("git")
            .arg("-C")
            .arg(cwd)
            .args(before_path)
            .arg(path)
            .args(after_path)
            .output()
            .unwrap();

        let command = format!(
            "git {} {} {}",
            before_path.join(" "),
            path.display(),
            after_path.join(" ")
        );
        assert_success(&command, output.status, &output.stderr);
    }

    fn assert_success(command: &str, status: ExitStatus, stderr: &[u8]) {
        assert!(
            status.success(),
            "{command} failed with {status}: {}",
            String::from_utf8_lossy(stderr)
        );
    }
}
