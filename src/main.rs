use std::{
    collections::{BTreeSet, HashMap, HashSet},
    env, fs,
    io::{IsTerminal, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::atomic::{AtomicUsize, Ordering},
    thread::{self},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use clap::{Args, CommandFactory, Parser, Subcommand, ValueEnum};
use clap_complete::{Shell, generate};
use dialoguer::{Confirm, Input};
use fs2::FileExt;
use serde_yaml::{Mapping, Value};
use similar::TextDiff;

mod state;

use state::{
    Cache, Config, Launchers, ManagedFile, Paths, Project, ProjectMetadata, ScanRoot, Usage,
};

#[derive(Parser)]
#[command(about = "macOS project, worktree, and configuration helper", version)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Create the default configuration file if it does not exist.
    Init,
    /// Interactively configure applications, scan roots, cache, and Raycast.
    Setup,
    /// Interactively edit current applications, workspace, and scan roots.
    Edit,
    /// Remove all devx local configuration after confirmation.
    Reset {
        /// Confirm removal without an interactive prompt.
        #[arg(long)]
        yes: bool,
    },
    /// Show the bundled manual, including installation and complete workflows.
    Man,
    /// Check local tools, configured applications, and devx setup.
    Doctor,
    /// Generate shell completion scripts to standard output.
    Completions { shell: CompletionShell },
    #[command(subcommand)]
    Raycast(RaycastCommand),
    #[command(subcommand)]
    Launcher(LauncherCommand),
    #[command(subcommand)]
    Project(ProjectCommand),
    /// Open a registered project or worktree in configured applications.
    Open(OpenArgs),
    /// List local and origin branches for a project or repository.
    Branches(BranchesArgs),
    /// Open or configure the terminal workspace.
    Workspace(WorkspaceArgs),
    /// Interactively select common project, worktree, and configuration actions.
    Pick,
    #[command(subcommand)]
    Worktree(WorktreeCommand),
    #[command(subcommand)]
    Config(ConfigCommand),
}

#[derive(Subcommand)]
enum ProjectCommand {
    /// Register a Git repository or worktree.
    Add {
        path: PathBuf,
        #[arg(long)]
        name: Option<String>,
    },
    /// Show all registered projects.
    List,
    /// Unregister a project without deleting its checkout.
    Remove {
        name: String,
        /// Confirm removal without an interactive prompt.
        #[arg(long)]
        yes: bool,
    },
    /// Add a directory scanned when the project cache is refreshed.
    AddRoot {
        path: PathBuf,
        #[arg(long)]
        name: Option<String>,
    },
    /// Rename a configured scan root without scanning repositories.
    RenameRoot { name: String, new_name: String },
    /// Remove a scan root from devx state without deleting repositories.
    RemoveRoot {
        name: String,
        /// Confirm removal without an interactive prompt.
        #[arg(long)]
        yes: bool,
    },
    /// Refresh the cached repository and worktree list from scan roots.
    Refresh,
    /// Clone a repository into a named scan root.
    Clone { root: String, url: String },
    /// Configure overlay files for a project or worktree.
    Setup { project: Option<String> },
    /// Set the overlay owner used by a registered project.
    SetTemplate {
        name: String,
        template_project: String,
    },
}

#[derive(Subcommand)]
enum WorktreeCommand {
    /// Create a worktree from the latest origin default branch.
    Create {
        /// Registered primary project.
        project: String,
        /// Branch name for the worktree.
        branch: String,
        /// Check out an existing branch instead of creating a new one; uses local BRANCH or cached origin/BRANCH
        #[arg(long)]
        existing: bool,
        /// Registry name. Defaults to <project>-<branch>.
        #[arg(long)]
        name: Option<String>,
        /// Do not open the worktree in the configured editor.
        #[arg(long)]
        no_editor: bool,
        /// Do not open the worktree in the configured terminal.
        #[arg(long)]
        no_terminal: bool,
    },
    /// Remove a registered worktree and its Git worktree directory.
    Remove {
        /// Registered worktree name.
        project: String,
        /// Remove even when the worktree has uncommitted changes.
        #[arg(long)]
        force: bool,
        /// Confirm removal without an interactive prompt.
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Subcommand)]
enum RaycastCommand {
    /// Install the bundled Raycast Script Command in a local directory.
    Install,
    /// Start the picker in the configured Raycast terminal launcher.
    Pick,
}

#[derive(Subcommand)]
enum LauncherCommand {
    /// Interactively choose configured applications for devx roles.
    Edit,
    /// Print the configured launcher token arrays.
    List,
}

#[derive(Clone, ValueEnum)]
enum CompletionShell {
    Zsh,
    Fish,
}

#[derive(Args)]
struct OpenArgs {
    name: String,
    /// Named launcher profile or built-in target: terminal, workspace, config-editor, editor-terminal, editor-workspace. Defaults to terminal for automation.
    #[arg(long, default_value = "terminal")]
    profile: String,
}

#[derive(Args)]
struct BranchesArgs {
    /// Registered project name or path to a Git repository. Defaults to the current repository.
    project: Option<String>,
    /// Fetch and prune origin before listing branches.
    #[arg(long)]
    fetch: bool,
    /// Print machine-readable JSON.
    #[arg(long)]
    json: bool,
}

#[derive(Args)]
struct WorkspaceArgs {
    /// Project or worktree to open in the workspace.
    name: Option<String>,
    /// Interactively configure the workspace behavior.
    #[arg(long)]
    configure: bool,
}

#[derive(Subcommand)]
enum ConfigCommand {
    /// Preview and apply all configured overlays to a project or worktree.
    Apply {
        project: String,
        /// Confirm the previewed changes without an interactive prompt.
        #[arg(long)]
        yes: bool,
    },
    /// Print files configured for a project's overlay layers.
    List { project: String },
    /// Create an empty global overlay file and open the global overlay directory.
    GlobalAdd,
    /// Search mapped base and overlay configuration with ripgrep.
    Search { project: String, query: String },
}

fn default_editor() -> Vec<String> {
    vec![
        "open".into(),
        "-a".into(),
        "IntelliJ IDEA".into(),
        "{path}".into(),
    ]
}

fn default_terminal() -> Vec<String> {
    vec![
        "open".into(),
        "-a".into(),
        "Ghostty".into(),
        "{path}".into(),
    ]
}

fn default_config_editor() -> Vec<String> {
    vec!["open".into(), "-a".into(), "Zed".into(), "{path}".into()]
}

fn default_raycast_terminal() -> Vec<String> {
    raycast_terminal_launcher("Ghostty")
}

fn raycast_terminal_launcher(application: &str) -> Vec<String> {
    vec![
        "open".into(),
        "-n".into(),
        "-a".into(),
        application.into(),
        "--args".into(),
        "-e".into(),
        "zsh".into(),
        "-ilc".into(),
        "{command}; status=$?; if (( status != 0 )); then print -u2 \"devx failed with status $status\"; read \"?Press Enter to close...\"; fi; exit $status".into(),
    ]
}

fn default_vcs() -> Vec<String> {
    vec!["lazygit".into()]
}

fn default_picker_profiles() -> Vec<String> {
    vec![
        "terminal".into(),
        "editor-terminal".into(),
        "editor-workspace".into(),
        "config-editor".into(),
    ]
}

fn main() -> Result<()> {
    let paths = Paths::from_environment()?;
    run(Cli::parse().command, &paths)
}

fn run(command: Commands, paths: &Paths) -> Result<()> {
    let _lock = command_uses_config(&command)
        .then(|| ConfigLock::acquire(paths))
        .transpose()?;
    match command {
        Commands::Init => init(paths),
        Commands::Setup => setup(paths),
        Commands::Edit => edit(paths),
        Commands::Reset { yes } => reset(paths, yes),
        Commands::Man => show_man_page(),
        Commands::Doctor => doctor(paths),
        Commands::Completions { shell } => completions(shell),
        Commands::Raycast(command) => raycast(command),
        Commands::Launcher(command) => launcher(command, paths),
        Commands::Project(command) => project(command, paths),
        Commands::Open(args) => open(args, paths),
        Commands::Branches(args) => branches(args, paths),
        Commands::Workspace(args) => workspace(args, paths),
        Commands::Pick => pick(paths),
        Commands::Worktree(command) => worktree(command, paths),
        Commands::Config(command) => config(command, paths),
    }
}

fn command_uses_config(command: &Commands) -> bool {
    !matches!(
        command,
        Commands::Man | Commands::Completions { .. } | Commands::Raycast(RaycastCommand::Install)
    )
}

fn completions(shell: CompletionShell) -> Result<()> {
    let shell = match shell {
        CompletionShell::Zsh => Shell::Zsh,
        CompletionShell::Fish => Shell::Fish,
    };
    let mut command = Cli::command();
    generate(shell, &mut command, "devx", &mut std::io::stdout());
    Ok(())
}

fn doctor(paths: &Paths) -> Result<()> {
    let config = paths
        .config_file()
        .exists()
        .then(|| load_config(paths))
        .transpose()?;
    let mut failures = 0;
    let mut check = |label: &str, available: bool, hint: &str| {
        if available {
            println!("ok    {label}");
        } else {
            println!("missing {label}\n  {hint}");
            failures += 1;
        }
    };
    check(
        "Git",
        command_exists("git"),
        "install Xcode Command Line Tools",
    );
    check("fzf", command_exists("fzf"), "brew install fzf");
    check_launcher(
        "editor",
        &config
            .as_ref()
            .map_or_else(default_editor, |config| config.launchers.editor.clone()),
        &mut check,
    );
    check_launcher(
        "terminal",
        &config
            .as_ref()
            .map_or_else(default_terminal, |config| config.launchers.terminal.clone()),
        &mut check,
    );
    check_launcher(
        "configuration editor",
        &config
            .as_ref()
            .map_or_else(default_config_editor, |config| {
                config.launchers.config_editor.clone()
            }),
        &mut check,
    );
    check_launcher(
        "Raycast terminal",
        &config
            .as_ref()
            .map_or_else(default_raycast_terminal, |config| {
                config.launchers.raycast_terminal.clone()
            }),
        &mut check,
    );
    for profile in &config
        .as_ref()
        .map_or_else(Launchers::default, |config| config.launchers.clone())
        .profiles
    {
        check_launcher(
            &format!("profile {}", profile.id),
            &profile.command,
            &mut check,
        );
    }
    if config
        .as_ref()
        .is_none_or(|config| config.workspace.enabled)
    {
        let vcs = config
            .as_ref()
            .map_or_else(default_vcs, |config| config.workspace.vcs.clone());
        let command = vcs.first().context("workspace VCS command is empty")?;
        check(
            "workspace VCS",
            command_exists(command),
            "install the configured VCS tool or set [workspace].enabled = false",
        );
    }
    check(
        "configuration",
        paths.config_file().exists(),
        "run devx init",
    );
    let raycast_script = env::var_os("HOME").map(PathBuf::from).map(|home| {
        home.join("Library/Application Support/Raycast/Script Commands/devx/devx-pick.sh")
    });
    if !raycast_script.as_ref().is_some_and(|path| path.exists()) {
        println!("optional Raycast script\n  Install with: devx raycast install");
    }
    if config
        .as_ref()
        .is_some_and(|config| config.roots.is_empty())
    {
        println!("warning no scan roots\n  Run: devx project add-root <path>");
    }
    if failures == 0 {
        println!("devx is ready.");
        Ok(())
    } else {
        bail!("{failures} required or configured component(s) missing")
    }
}

fn command_exists(command: &str) -> bool {
    Command::new(command).arg("--version").output().is_ok()
}

fn application_exists(application: &str) -> bool {
    Command::new("open")
        .args(["-Ra", application])
        .status()
        .is_ok_and(|status| status.success())
}

fn check_launcher(label: &str, launcher: &[String], check: &mut impl FnMut(&str, bool, &str)) {
    let Some((program, arguments)) = launcher.split_first() else {
        check(
            label,
            false,
            "configure the launcher as a non-empty token array",
        );
        return;
    };
    if program == "open"
        && let Some(application) = arguments
            .windows(2)
            .find_map(|pair| (pair[0] == "-a").then_some(pair[1].as_str()))
    {
        check(
            label,
            application_exists(application),
            "install the configured application or update [launchers]",
        );
        return;
    }
    check(
        label,
        command_exists(program),
        "install the configured command or update [launchers]",
    );
}

fn raycast(command: RaycastCommand) -> Result<()> {
    match command {
        RaycastCommand::Install => install_raycast_script(),
        RaycastCommand::Pick => raycast_pick(),
    }
}

fn raycast_pick() -> Result<()> {
    let paths = Paths::from_environment()?;
    let config = load_config(&paths)?;
    let executable = env::current_exe().context("cannot determine the devx executable path")?;
    let command = format!("{} pick", shell_quote(&executable.to_string_lossy()));
    if config.launchers.ghostty_tabs
        && launcher_application(&config.launchers.raycast_terminal) == Some("Ghostty")
    {
        return launch_ghostty_command_tab(&format!("zsh -ilc {}", shell_quote(&command)));
    }
    launch_command(
        &config.launchers.raycast_terminal,
        &command,
        "Raycast terminal",
    )
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn install_raycast_script() -> Result<()> {
    let script = raycast_script_path()?;
    let root = raycast_script_path()?
        .parent()
        .context("Raycast script has no parent")?
        .to_owned();
    let directory = script
        .parent()
        .context("Raycast script path has no parent")?;
    validate_path_components(&root, &script, true, "Raycast script")?;
    let existing = match fs::symlink_metadata(&script) {
        Ok(metadata) if metadata.file_type().is_file() => {
            Some(file_snapshot(&script, "Raycast script")?)
        }
        Ok(_) => bail!(
            "Raycast script path is not a regular file: {}",
            script.display()
        ),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error).context("cannot inspect installed Raycast script"),
    };
    if existing.is_some()
        && !Confirm::new()
            .with_prompt(format!(
                "Replace existing Raycast script at {}?",
                script.display()
            ))
            .default(false)
            .interact()?
    {
        println!("Raycast script was not changed.");
        return Ok(());
    }
    fs::create_dir_all(directory)?;
    validate_path_components(&root, &script, true, "Raycast script")?;
    let temporary = temporary_path(&script, "raycast");
    if let Err(error) = (|| -> Result<()> {
        create_temporary_file(&temporary, include_bytes!("../raycast/devx-pick.sh"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&temporary, fs::Permissions::from_mode(0o755))?;
            fs::File::open(&temporary)?.sync_all()?;
        }
        Ok(())
    })() {
        let cleanup = remove_file_report(&temporary);
        return Err(error).context(cleanup);
    }
    if let Err(error) = validate_path_components(&root, &script, true, "Raycast script") {
        let cleanup = remove_file_report(&temporary);
        return Err(error).context(cleanup);
    }
    if let Err(error) = validate_file_snapshot(&script, existing.as_ref(), "Raycast script") {
        let cleanup = remove_file_report(&temporary);
        return Err(error).context(cleanup);
    }
    fs::rename(&temporary, &script).with_context(|| {
        let cleanup = remove_file_report(&temporary);
        format!(
            "cannot install Raycast script {}; {cleanup}",
            script.display()
        )
    })?;
    sync_directory(directory).with_context(|| {
        format!(
            "Raycast script was installed at {}, but directory durability could not be confirmed",
            script.display()
        )
    })?;
    println!("Installed Raycast script\n  {}", script.display());
    println!(
        "\nNext steps\n  1. Raycast Settings > Extensions > Script Commands > Add Directory\n  2. Add the directory above\n  3. Bind Devx Pick to a hotkey"
    );
    Ok(())
}

fn raycast_script_path() -> Result<PathBuf> {
    Ok(
        PathBuf::from(env::var_os("HOME").context("HOME is not set")?)
            .join("Library/Application Support/Raycast/Script Commands/devx/devx-pick.sh"),
    )
}

fn show_man_page() -> Result<()> {
    let manual = env::temp_dir().join(format!("devx-{}.1", std::process::id()));
    fs::write(&manual, include_bytes!("../docs/devx.1"))?;
    let status = Command::new("man")
        .arg(&manual)
        .status()
        .context("could not start man; use 'devx --help' for command help")?;
    fs::remove_file(&manual).ok();
    if status.success() {
        Ok(())
    } else {
        bail!("man failed with status {status}")
    }
}

fn pick(paths: &Paths) -> Result<()> {
    require_fzf()?;
    let Some(action) = select_one(
        "Choose an action",
        &[
            "Open project or worktree".to_owned(),
            "Clone repository".to_owned(),
            "Create worktree".to_owned(),
            "Remove worktree".to_owned(),
            "Set up configuration overlays".to_owned(),
            "Apply configuration overlays".to_owned(),
        ],
    )?
    else {
        return Ok(());
    };

    match action.as_str() {
        "Open project or worktree" => pick_open(paths),
        "Clone repository" => pick_clone(paths),
        "Create worktree" => pick_worktree(paths),
        "Remove worktree" => pick_remove_worktree(paths),
        "Set up configuration overlays" => project_setup(None, paths),
        "Apply configuration overlays" => pick_config(paths),
        _ => unreachable!("picker returned an unknown action"),
    }
}

fn pick_clone(paths: &Paths) -> Result<()> {
    let mut config = load_config(paths)?;
    if config.roots.is_empty() {
        println!("No scan roots are configured. Run: devx setup or devx project add-root <path>");
        return Ok(());
    }
    let roots = config
        .roots
        .iter()
        .map(|root| format!("{}\t{}", root.name, root.path.display()))
        .collect::<Vec<_>>();
    let Some(root) = select_table("Choose a scan root", "ROOT\tLOCATION", &roots)? else {
        return Ok(());
    };
    let url: String = Input::new()
        .with_prompt("Git repository URL")
        .interact_text()?;
    let destination = clone_project(&config, &root, &url)?;
    println!("Refreshing project cache...");
    let refresh_error = refresh_project_cache(&mut config)
        .and_then(|()| save_config(paths, &config))
        .err();
    if let Some(error) = &refresh_error {
        eprintln!(
            "warning: repository was cloned, but the project cache could not be refreshed: {error}\n  Refresh with: devx project refresh"
        );
    }

    let project = available_projects(&config)
        .ok()
        .and_then(|projects| {
            projects
                .into_iter()
                .find(|project| project.path == destination)
        })
        .unwrap_or_else(|| Project {
            name: destination
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| "cloned-repository".to_owned()),
            path: destination.clone(),
            template_project: None,
            branch: None,
            is_worktree: false,
        });
    if let Err(error) = launch(&config.launchers.editor, &project.path, "editor") {
        eprintln!(
            "warning: repository was cloned, but it could not be opened: {error}\n  Open manually: {}",
            project.path.display()
        );
    }
    if let Err(error) = launch_workspace(&config, &project) {
        eprintln!(
            "warning: repository was cloned, but the terminal workspace could not be opened: {error}\n  Open manually: {}",
            project.path.display()
        );
    }
    if refresh_error.is_none()
        && let Err(error) = record_open(&mut config, &project.name, paths)
    {
        eprintln!("warning: repository was cloned, but usage could not be recorded: {error}");
    }
    Ok(())
}

fn pick_open(paths: &Paths) -> Result<()> {
    let mut config = load_config(paths)?;
    let available = available_projects(&config)?;
    if available.is_empty() {
        println!(
            "No projects are available. Run: devx project add-root <path>, devx project add <path>, or devx setup"
        );
        return Ok(());
    }
    let groups = project_groups(&available, &config.usage);
    let Some(repository) = select_table(
        "Choose a project",
        "PROJECT\tCHECKOUTS",
        &groups
            .iter()
            .map(|group| format!("{}\t{}\t{}", group.name, group.name, group.projects.len()))
            .collect::<Vec<_>>(),
    )?
    else {
        return Ok(());
    };
    let group = groups
        .iter()
        .find(|group| group.name == repository)
        .context("selected project group is no longer available")?;
    let mut checkouts = group.projects.clone();
    checkouts.sort_by(|left, right| checkout_sort_key(left).cmp(&checkout_sort_key(right)));
    let Some(name) = select_project_cached("Choose a checkout", &checkouts, &config.metadata)?
    else {
        return Ok(());
    };
    let project = get_project(&available, &name)?;
    let profile = select_profile(&config.launchers)?;
    launch_profile(&config, project, &profile)?;
    refresh_project_status(&mut config, &project.path)?;
    save_cache(paths, &config)?;
    record_open(&mut config, &name, paths)
}

fn select_profile(launchers: &Launchers) -> Result<String> {
    validate_picker_profiles(launchers)?;
    let choices = profile_choices(launchers, &launchers.picker_profiles)?;
    select_table("Choose an opening profile", "ID\tPROFILE", &choices)?
        .map(|value| value.split('\t').next().unwrap_or(&value).to_owned())
        .context("opening profile selection was cancelled")
}

struct ProjectGroup<'a> {
    name: String,
    projects: Vec<&'a Project>,
    last_opened: u64,
    opens: u64,
}

fn project_groups<'a>(
    projects: &'a [Project],
    usage: &HashMap<String, Usage>,
) -> Vec<ProjectGroup<'a>> {
    let mut groups: HashMap<String, ProjectGroup<'a>> = HashMap::new();
    for project in projects {
        let group = groups
            .entry(project.template_name().to_owned())
            .or_insert_with(|| ProjectGroup {
                name: project.template_name().to_owned(),
                projects: Vec::new(),
                last_opened: 0,
                opens: 0,
            });
        let project_usage = usage.get(&project.name).cloned().unwrap_or_default();
        group.last_opened = group.last_opened.max(project_usage.last_opened);
        group.opens += project_usage.opens;
        group.projects.push(project);
    }
    let mut groups: Vec<_> = groups.into_values().collect();
    groups.sort_by(|left, right| {
        right
            .last_opened
            .cmp(&left.last_opened)
            .then_with(|| right.opens.cmp(&left.opens))
            .then_with(|| left.name.cmp(&right.name))
    });
    groups
}

fn checkout_sort_key(project: &Project) -> (u8, &str) {
    (
        u8::from(project.is_worktree),
        project.branch.as_deref().unwrap_or(""),
    )
}

fn pick_worktree(paths: &Paths) -> Result<()> {
    let config = load_config(paths)?;
    let available = available_projects(&config)?;
    let primary_projects: Vec<_> = available
        .iter()
        .filter(|project| project.template_project.is_none())
        .collect();
    if primary_projects.is_empty() {
        println!(
            "No primary projects are available. Register or discover a repository before creating a worktree."
        );
        return Ok(());
    }
    let Some(project) = select_project_cached(
        "Choose a primary project",
        &primary_projects,
        &config.metadata,
    )?
    else {
        return Ok(());
    };
    let branch: String = Input::new()
        .with_prompt("New branch name")
        .interact_text()?;
    worktree_create(project, branch, None, false, false, false, paths)
}

fn pick_remove_worktree(paths: &Paths) -> Result<()> {
    let config = load_config(paths)?;
    let available = available_projects(&config)?;
    let worktrees: Vec<_> = available
        .iter()
        .filter(|project| project.is_worktree)
        .collect();
    if worktrees.is_empty() {
        println!("No worktrees exist.");
        return Ok(());
    }
    let Some(name) =
        select_project_cached("Choose a worktree to remove", &worktrees, &config.metadata)?
    else {
        return Ok(());
    };
    let selected = get_project(&available, &name)?;
    let dirty = is_dirty(&selected.path);
    let prompt = if dirty {
        format!("'{name}' is dirty. Force-remove it and discard uncommitted changes?")
    } else {
        format!("Remove worktree '{name}'?")
    };
    if !Confirm::new()
        .with_prompt(prompt)
        .default(false)
        .interact()?
    {
        println!("Worktree was not removed.");
        return Ok(());
    }
    worktree_remove(&name, dirty, true, paths)
}

fn pick_config(paths: &Paths) -> Result<()> {
    let config = load_config(paths)?;
    let available = available_projects(&config)?;
    if available.is_empty() {
        println!(
            "No projects are available. Register or discover a project before applying overlays."
        );
        return Ok(());
    }
    let groups = project_groups(&available, &config.usage);
    let Some(repository) = select_table(
        "Choose a project",
        "PROJECT\tCHECKOUTS",
        &groups
            .iter()
            .map(|group| format!("{}\t{}\t{}", group.name, group.name, group.projects.len()))
            .collect::<Vec<_>>(),
    )?
    else {
        return Ok(());
    };
    let group = groups
        .iter()
        .find(|group| group.name == repository)
        .context("selected project group is no longer available")?;
    let mut checkouts = group.projects.clone();
    checkouts.sort_by(|left, right| checkout_sort_key(left).cmp(&checkout_sort_key(right)));
    let Some(project) = select_project_cached("Choose a checkout", &checkouts, &config.metadata)?
    else {
        return Ok(());
    };
    let selected_project = get_project(&available, &project)?;
    let copy_files = discover_copy_files(&paths.global_overlays_dir())?;
    let selected_copy_files = if copy_files.is_empty() {
        Vec::new()
    } else {
        println!("Global copy files are available outside src.");
        select_many(
            "Select files to copy (TAB selects, ENTER confirms; ESC skips)",
            &copy_files
                .iter()
                .map(|path| path.display().to_string())
                .collect::<Vec<_>>(),
        )?
        .into_iter()
        .map(PathBuf::from)
        .collect()
    };
    if !configured_overlay_destinations(paths, &config, selected_project)?.is_empty() {
        config_apply(paths, &project, false)?;
    } else {
        println!("No overlay files configured for {project}; continuing with global copies.");
    }
    copy_global_files(paths, &project, &selected_copy_files)
}

fn init(paths: &Paths) -> Result<()> {
    if paths.config_file().exists() {
        println!(
            "Configuration already exists\n  {}",
            paths.config_file().display()
        );
        return Ok(());
    }
    save_config(paths, &Config::default())?;
    println!("Created configuration\n  {}", paths.config_file().display());
    Ok(())
}

fn setup(paths: &Paths) -> Result<()> {
    let mut config = if paths.config_file().exists() {
        load_config(paths)?
    } else {
        Config::default()
    };
    configure_launchers(&mut config)?;
    save_config(paths, &config)?;
    if let Err(error) = configure_roots(&mut config) {
        eprintln!("Setup stopped: launcher settings were saved; scan root changes were not saved.");
        return Err(error);
    }
    println!(
        "Setup summary\n  Scan roots: {}\n  Launcher settings: saved",
        config.roots.len()
    );
    if !Confirm::new()
        .with_prompt("Save scan root changes and refresh the project cache?")
        .default(true)
        .interact()?
    {
        println!("Setup stopped. Launcher settings were saved; scan root changes were not saved.");
        return Ok(());
    }
    save_config(paths, &config)?;
    if let Err(error) = refresh_project_cache(&mut config) {
        eprintln!(
            "Setup stopped: launcher and scan root settings were saved, but the project cache was not refreshed.\n  Recover with: devx project refresh"
        );
        return Err(error);
    }
    save_cache(paths, &config)?;
    println!(
        "Configured project cache\n  {} project(s)",
        config.cached_projects.len()
    );
    if Confirm::new()
        .with_prompt("Install the Raycast Devx Pick command?")
        .default(false)
        .interact()?
    {
        install_raycast_script()?;
    }
    println!("\nSetup complete\n  Run: devx doctor");
    print_recommended_tools(&config);
    Ok(())
}

fn edit(paths: &Paths) -> Result<()> {
    let mut config = load_config(paths)?;
    configure_launchers(&mut config)?;
    configure_workspace(&mut config)?;
    if !config.roots.is_empty() {
        println!("Current scan roots:");
        for root in &config.roots {
            println!("  {}\t{}", root.name, root.path.display());
        }
    }
    configure_roots(&mut config)?;
    save_config(paths, &config)?;
    refresh_project_cache(&mut config)?;
    save_config(paths, &config)?;
    println!("Updated devx settings.");
    Ok(())
}

fn print_recommended_tools(config: &Config) {
    let mut missing = Vec::new();
    if !application_exists("Ghostty") {
        missing.push("Ghostty: brew install --cask ghostty");
    }
    if !application_exists("Zed") {
        missing.push("Zed: brew install --cask zed");
    }
    if config.workspace.enabled && !command_exists("lazygit") {
        missing.push("LazyGit: brew install lazygit");
    }
    if missing.is_empty() {
        return;
    }
    println!("\nOptional recommended tools");
    for tool in missing {
        println!("  {tool}");
    }
}

fn reset(paths: &Paths, yes: bool) -> Result<()> {
    if !paths.config_dir.exists() {
        println!(
            "No devx configuration exists\n  {}",
            paths.config_dir.display()
        );
    } else if !confirm_destructive(
        &format!(
            "Remove all devx configuration and overlays from {}? Repositories will not be changed",
            paths.config_dir.display()
        ),
        yes,
    )? {
        println!("Configuration was not removed.");
        return Ok(());
    } else {
        fs::remove_dir_all(&paths.config_dir)?;
        println!("Removed devx configuration.");
    }
    let script = raycast_script_path()?;
    let root = raycast_script_path()?
        .parent()
        .context("Raycast script has no parent")?
        .to_owned();
    let metadata = match fs::symlink_metadata(&script) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error).context("cannot inspect installed Raycast script"),
    };
    validate_path_components(&root, &script, false, "Raycast script")?;
    if !metadata.file_type().is_file() {
        bail!(
            "Raycast script path is not a regular file: {}",
            script.display()
        );
    }
    let snapshot = file_snapshot(&script, "Raycast script")?;
    let bundled = include_bytes!("../raycast/devx-pick.sh");
    let modified = snapshot.contents != bundled;
    let prompt = if modified {
        format!(
            "Raycast script at {} differs from the bundled script. Remove it anyway?",
            script.display()
        )
    } else {
        format!("Remove installed Raycast script at {}?", script.display())
    };
    if !confirm_destructive(&prompt, yes)? {
        println!("Raycast script was not changed.");
        return Ok(());
    }
    validate_path_components(&root, &script, false, "Raycast script").with_context(|| {
        "configuration removal completed, but Raycast cleanup was refused because its path changed"
    })?;
    validate_file_snapshot(&script, Some(&snapshot), "Raycast script").with_context(|| {
        "configuration removal completed, but Raycast cleanup was refused because the script changed"
    })?;
    fs::remove_file(&script).with_context(|| {
        format!(
            "configuration removal completed, but cannot remove Raycast script {}",
            script.display()
        )
    })?;
    remove_empty_parent_directories(script.parent(), &root);
    println!("Removed Raycast script.");
    Ok(())
}

fn validate_path_components(
    root: &Path,
    target: &Path,
    allow_missing: bool,
    label: &str,
) -> Result<()> {
    let relative = target
        .strip_prefix(root)
        .with_context(|| format!("{label} path is outside its trusted root"))?;
    let mut current = root.to_owned();
    for component in relative.components() {
        current.push(component);
        match fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                bail!(
                    "refusing symlinked {label} path component {}",
                    current.display()
                )
            }
            Ok(_) => {}
            Err(error) if allow_missing && error.kind() == std::io::ErrorKind::NotFound => break,
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("cannot inspect {label} path {}", current.display()));
            }
        }
    }
    Ok(())
}

fn file_snapshot(path: &Path, label: &str) -> Result<FileSnapshot> {
    Ok(FileSnapshot {
        identity: file_identity(path)?,
        contents: fs::read(path)
            .with_context(|| format!("cannot read {label} {}", path.display()))?,
    })
}

fn validate_file_snapshot(path: &Path, expected: Option<&FileSnapshot>, label: &str) -> Result<()> {
    match expected {
        Some(expected) => {
            let current = file_snapshot(path, label)?;
            if current.identity != expected.identity || current.contents != expected.contents {
                bail!("{label} changed after confirmation: {}", path.display());
            }
        }
        None => match fs::symlink_metadata(path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Ok(_) => bail!("{label} appeared after confirmation: {}", path.display()),
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("cannot inspect {label} path {}", path.display()));
            }
        },
    }
    Ok(())
}

fn confirm_destructive(prompt: &str, yes: bool) -> Result<bool> {
    if yes {
        return Ok(true);
    }
    if !std::io::stdin().is_terminal() {
        bail!("destructive command requires --yes when standard input is not a terminal");
    }
    Confirm::new()
        .with_prompt(prompt)
        .default(false)
        .interact()
        .map_err(Into::into)
}

fn remove_empty_parent_directories(mut directory: Option<&Path>, boundary: &Path) {
    while let Some(path) = directory {
        if path == boundary || !path.starts_with(boundary) || fs::remove_dir(path).is_err() {
            break;
        }
        directory = path.parent();
    }
}

fn launcher(command: LauncherCommand, paths: &Paths) -> Result<()> {
    let mut config = load_config(paths)?;
    match command {
        LauncherCommand::Edit => {
            configure_launchers(&mut config)?;
            save_config(paths, &config)?;
            println!("Updated launchers.");
        }
        LauncherCommand::List => print_launchers(&config.launchers),
    }
    Ok(())
}

fn configure_launchers(config: &mut Config) -> Result<()> {
    let applications = discover_applications()?;
    choose_launcher(
        "IDE/editor",
        &applications,
        &mut config.launchers.editor,
        false,
    )?;
    choose_launcher(
        "terminal",
        &applications,
        &mut config.launchers.terminal,
        false,
    )?;
    choose_launcher(
        "configuration editor",
        &applications,
        &mut config.launchers.config_editor,
        false,
    )?;
    choose_launcher(
        "Raycast terminal",
        &applications,
        &mut config.launchers.raycast_terminal,
        true,
    )?;
    for profile in &mut config.launchers.profiles {
        choose_launcher(
            &format!("named profile '{}'", profile.name),
            &applications,
            &mut profile.command,
            false,
        )?;
    }
    configure_picker_profiles(&mut config.launchers)?;
    Ok(())
}

fn configure_picker_profiles(launchers: &mut Launchers) -> Result<()> {
    let choices = available_profile_ids(launchers)
        .into_iter()
        .map(|id| format!("{id}\t{}", profile_name(launchers, id).unwrap_or(id)))
        .collect::<Vec<_>>();
    let selected = select_many(
        "Select opening profiles for devx pick (TAB selects, ENTER confirms)",
        &choices,
    )?;
    if selected.is_empty() {
        bail!("devx pick requires at least one opening profile");
    }
    launchers.picker_profiles = selected
        .into_iter()
        .map(|choice| choice.split('\t').next().unwrap_or(&choice).to_owned())
        .collect();
    Ok(())
}

fn configure_roots(config: &mut Config) -> Result<()> {
    loop {
        let path: String = Input::new()
            .with_prompt("Scan root to add (example: ~/dev; Enter finishes)")
            .allow_empty(true)
            .interact_text()?;
        if path.trim().is_empty() {
            break;
        }
        let path = fs::canonicalize(expand_home_path(path.trim())?)?;
        if !path.is_dir() {
            bail!("{} is not a directory", path.display());
        }
        if config.roots.iter().any(|root| root.path == path) {
            println!("Already configured\n  {}", path.display());
            continue;
        }
        let default_name = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let name: String = Input::new()
            .with_prompt(format!("Scan root name (Enter uses {default_name})"))
            .allow_empty(true)
            .interact_text()?;
        let name = if name.trim().is_empty() {
            default_name
        } else {
            name
        };
        if config.roots.iter().any(|root| root.name == name) {
            bail!("a root named '{name}' is already configured");
        }
        config.roots.push(ScanRoot { name, path });
    }
    config
        .roots
        .sort_by(|left, right| left.name.cmp(&right.name));
    Ok(())
}

fn expand_home_path(path: &str) -> Result<PathBuf> {
    if path == "~" {
        return env::var_os("HOME")
            .map(PathBuf::from)
            .context("HOME is not set");
    }
    if let Some(path) = path.strip_prefix("~/") {
        let home = PathBuf::from(env::var_os("HOME").context("HOME is not set")?);
        return Ok(home.join(path));
    }
    Ok(PathBuf::from(path))
}

fn discover_applications() -> Result<Vec<String>> {
    let mut applications = BTreeSet::new();
    let mut directories = vec![PathBuf::from("/Applications")];
    if let Some(home) = env::var_os("HOME") {
        directories.push(PathBuf::from(home).join("Applications"));
    }
    if let Ok(output) = Command::new("brew")
        .args(["--prefix", "--caskroom"])
        .output()
        && output.status.success()
    {
        let caskroom = PathBuf::from(String::from_utf8_lossy(&output.stdout).trim());
        if caskroom.is_dir() {
            for cask in fs::read_dir(caskroom)? {
                let cask = cask?.path();
                if let Some(version) = fs::read_dir(&cask)?.next() {
                    directories.push(version?.path());
                }
            }
        }
    }
    for directory in directories {
        collect_applications(&directory, &mut applications)?;
    }
    Ok(applications.into_iter().collect())
}

fn collect_applications(directory: &Path, applications: &mut BTreeSet<String>) -> Result<()> {
    if !directory.is_dir() {
        return Ok(());
    }
    for entry in fs::read_dir(directory)? {
        let path = entry?.path();
        if path.extension().is_some_and(|extension| extension == "app")
            && let Some(name) = path.file_stem()
        {
            applications.insert(name.to_string_lossy().into_owned());
        }
    }
    Ok(())
}

fn choose_launcher(
    role: &str,
    applications: &[String],
    launcher: &mut Vec<String>,
    raycast: bool,
) -> Result<()> {
    let current = launcher_application(launcher).unwrap_or("custom");
    let mut choices = applications.to_vec();
    choices.push("Keep current".into());
    let Some(choice) = select_one(&format!("Choose {role} (current: {current})"), &choices)? else {
        return Ok(());
    };
    if choice == "Keep current" {
        return Ok(());
    }
    *launcher = if raycast {
        raycast_terminal_launcher(&choice)
    } else {
        vec!["open".into(), "-a".into(), choice, "{path}".into()]
    };
    Ok(())
}

fn launcher_application(launcher: &[String]) -> Option<&str> {
    launcher
        .windows(2)
        .find_map(|pair| (pair[0] == "-a").then_some(pair[1].as_str()))
}

fn print_launchers(launchers: &Launchers) {
    for (role, launcher) in [
        ("editor", &launchers.editor),
        ("terminal", &launchers.terminal),
        ("configuration editor", &launchers.config_editor),
        ("Raycast terminal", &launchers.raycast_terminal),
    ] {
        println!("{role}\n  {}\n", launcher.join(" "));
    }
    for profile in &launchers.profiles {
        println!(
            "profile {} ({})\n  {}\n",
            profile.id,
            profile.name,
            profile.command.join(" ")
        );
    }
}

fn project(command: ProjectCommand, paths: &Paths) -> Result<()> {
    let mut config = load_config(paths)?;
    validate_profiles(&config.launchers)?;
    match command {
        ProjectCommand::Add { path, name } => {
            let path = fs::canonicalize(&path)
                .with_context(|| format!("cannot access {}", path.display()))?;
            if !path.join(".git").exists() {
                bail!("{} is not a Git repository or worktree", path.display());
            }
            let name = name.unwrap_or_else(|| {
                path.file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned()
            });
            if !project_name_available(&config, &name)? {
                bail!(
                    "a project named '{name}' is already registered; use --name to choose an alias"
                );
            }
            config.projects.push(Project {
                name: name.clone(),
                path,
                template_project: None,
                branch: None,
                is_worktree: false,
            });
            config
                .projects
                .sort_by(|left, right| left.name.cmp(&right.name));
            save_config(paths, &config)?;
            refresh_project_cache(&mut config)?;
            save_cache(paths, &config)?;
            println!("Registered {name}");
        }
        ProjectCommand::List => {
            for project in available_projects(&config)? {
                println!(
                    "{}\t{}\t{}",
                    project.name,
                    project.path.display(),
                    project.template_name()
                );
            }
        }
        ProjectCommand::Remove { name, yes } => {
            if !config.projects.iter().any(|project| project.name == name) {
                if config
                    .cached_projects
                    .iter()
                    .any(|project| project.name == name)
                {
                    bail!(
                        "project '{name}' is discovered from a scan root and cannot be unregistered individually"
                    );
                }
                bail!("no explicitly registered project named '{name}' exists");
            }
            if !confirm_destructive(
                &format!("Unregister project '{name}'? Its checkout files will not be deleted"),
                yes,
            )? {
                println!("Project was not unregistered.");
                return Ok(());
            }
            let removed_path = config
                .projects
                .iter()
                .find(|project| project.name == name)
                .map(|project| project.path.clone());
            config.projects.retain(|project| project.name != name);
            save_config(paths, &config)?;
            config
                .cached_projects
                .retain(|project| project.name != name);
            if let Some(path) = removed_path {
                config.metadata.remove(&path);
            }
            save_cache(paths, &config)?;
            println!("Unregistered {name}. Checkout files were not deleted.");
        }
        ProjectCommand::AddRoot { path, name } => {
            let path = fs::canonicalize(&path)
                .with_context(|| format!("cannot access {}", path.display()))?;
            if !path.is_dir() {
                bail!("{} is not a directory", path.display());
            }
            let name = name.unwrap_or_else(|| {
                path.file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned()
            });
            if config.roots.iter().any(|root| root.name == name) {
                bail!("a root named '{name}' is already registered");
            }
            config.roots.push(ScanRoot {
                name: name.clone(),
                path,
            });
            refresh_project_cache(&mut config)?;
            config
                .roots
                .sort_by(|left, right| left.name.cmp(&right.name));
            save_config(paths, &config)?;
            save_cache(paths, &config)?;
            println!("Added scan root {name}");
        }
        ProjectCommand::RenameRoot { name, new_name } => {
            if config.roots.iter().any(|root| root.name == new_name) {
                bail!("a root named '{new_name}' is already registered");
            }
            let root = config
                .roots
                .iter_mut()
                .find(|root| root.name == name)
                .with_context(|| format!("no scan root named '{name}' is registered"))?;
            root.name = new_name.clone();
            config
                .roots
                .sort_by(|left, right| left.name.cmp(&right.name));
            save_config(paths, &config)?;
            println!("Renamed scan root {name} to {new_name}");
        }
        ProjectCommand::RemoveRoot { name, yes } => {
            let root = config
                .roots
                .iter()
                .find(|root| root.name == name)
                .with_context(|| format!("no scan root named '{name}' is registered"))?;
            if !confirm_destructive(
                &format!(
                    "Remove scan root '{name}' at {} from devx? Repositories will not be deleted",
                    root.path.display()
                ),
                yes,
            )? {
                println!("Scan root was not removed.");
                return Ok(());
            }
            config.roots.retain(|root| root.name != name);
            refresh_project_cache(&mut config)?;
            save_config(paths, &config)?;
            save_cache(paths, &config)?;
            println!("Removed scan root {name}. Repositories were not deleted.");
        }
        ProjectCommand::Refresh => {
            println!("Scanning {} root(s)...", config.roots.len());
            refresh_project_cache(&mut config)?;
            save_config(paths, &config)?;
            save_cache(paths, &config)?;
            println!(
                "Refreshed {} cached project(s)",
                config.cached_projects.len()
            );
        }
        ProjectCommand::Clone { root, url } => {
            println!("Cloning {url} into scan root {root}...");
            clone_project(&config, &root, &url)?;
            println!("Refreshing project cache...");
            refresh_project_cache(&mut config)?;
            save_config(paths, &config)?;
            save_cache(paths, &config)?;
        }
        ProjectCommand::Setup { project } => return project_setup(project, paths),
        ProjectCommand::SetTemplate {
            name,
            template_project,
        } => {
            let available = available_projects(&config)?;
            let template_project = get_project(&available, &template_project)?
                .template_name()
                .to_owned();
            let project = config
                .projects
                .iter_mut()
                .find(|project| project.name == name)
                .with_context(|| format!("no project named '{name}' is registered"))?;
            project.template_project = (name != template_project).then_some(template_project);
            save_config(paths, &config)?;
            println!("Updated template project for {name}");
        }
    }
    Ok(())
}

const BUILTIN_PROFILES: [&str; 5] = [
    "terminal",
    "workspace",
    "config-editor",
    "editor-terminal",
    "editor-workspace",
];

fn validate_profiles(launchers: &Launchers) -> Result<()> {
    let mut ids = HashSet::new();
    for profile in &launchers.profiles {
        if profile.id.trim().is_empty() || !ids.insert(profile.id.as_str()) {
            bail!("launcher profile IDs must be unique and non-empty");
        }
        if BUILTIN_PROFILES.contains(&profile.id.as_str()) {
            bail!("launcher profile ID '{}' is reserved", profile.id);
        }
        if profile.command.is_empty() {
            bail!("launcher profile '{}' has an empty command", profile.id);
        }
    }
    Ok(())
}

fn validate_picker_profiles(launchers: &Launchers) -> Result<()> {
    validate_profiles(launchers)?;
    if launchers.picker_profiles.is_empty() {
        bail!("devx pick requires at least one opening profile");
    }
    let available = available_profile_ids(launchers);
    let mut ids = HashSet::new();
    for id in &launchers.picker_profiles {
        if !available.contains(&id.as_str()) || !ids.insert(id.as_str()) {
            bail!("picker profiles must be unique configured or built-in profile IDs");
        }
    }
    Ok(())
}

fn available_profile_ids(launchers: &Launchers) -> Vec<&str> {
    BUILTIN_PROFILES
        .into_iter()
        .chain(launchers.profiles.iter().map(|profile| profile.id.as_str()))
        .collect()
}

fn profile_name<'a>(launchers: &'a Launchers, id: &str) -> Option<&'a str> {
    launchers
        .profiles
        .iter()
        .find(|profile| profile.id == id)
        .map(|profile| profile.name.as_str())
        .or(match id {
            "terminal" => Some("Terminal"),
            "workspace" => Some("Workspace + LazyGit"),
            "config-editor" => Some("Configuration editor"),
            "editor-terminal" => Some("Primary editor + terminal"),
            "editor-workspace" => Some("Primary editor + workspace"),
            _ => None,
        })
}

fn profile_choices(launchers: &Launchers, ids: &[String]) -> Result<Vec<String>> {
    ids.iter()
        .map(|id| {
            profile_name(launchers, id)
                .map(|name| format!("{id}\t{name}"))
                .with_context(|| format!("unknown picker profile '{id}'"))
        })
        .collect()
}

fn clone_project(config: &Config, root_name: &str, url: &str) -> Result<PathBuf> {
    let root = config
        .roots
        .iter()
        .find(|root| root.name == root_name)
        .with_context(|| format!("no scan root named '{root_name}' is registered"))?;
    let url = url.trim();
    let repository_name = repository_name_from_url(url)?;
    let destination = root.path.join(&repository_name);
    if destination.exists() {
        bail!("destination already exists: {}", destination.display());
    }
    let destination = destination.to_string_lossy();
    run_git_vec(&root.path, &["clone", url, &destination])?;
    println!("Cloned {repository_name}\n  {}", root.path.display());
    Ok(destination.into_owned().into())
}

fn repository_name_from_url(url: &str) -> Result<String> {
    let repository = url
        .trim_end_matches('/')
        .rsplit(['/', ':'])
        .next()
        .unwrap_or_default()
        .strip_suffix(".git")
        .unwrap_or_else(|| {
            url.trim_end_matches('/')
                .rsplit(['/', ':'])
                .next()
                .unwrap_or_default()
        });
    if repository.is_empty() || repository == "." || repository == ".." {
        bail!("cannot derive a repository name from '{url}'");
    }
    Ok(repository.to_owned())
}

fn available_projects(config: &Config) -> Result<Vec<Project>> {
    let mut projects = config.projects.clone();
    projects.extend(config.cached_projects.clone());
    finalize_projects(projects)
}

fn refresh_project_status(config: &mut Config, path: &Path) -> Result<()> {
    let project = config
        .projects
        .iter()
        .chain(config.cached_projects.iter())
        .find(|project| project.path == path)
        .cloned()
        .with_context(|| format!("project path is not cached: {}", path.display()))?;
    config.metadata.insert(
        path.to_owned(),
        ProjectMetadata {
            project,
            status: if is_dirty(path) { "dirty" } else { "clean" }.into(),
            status_checked_at: unix_timestamp()?,
        },
    );
    Ok(())
}

fn project_name_available(config: &Config, name: &str) -> Result<bool> {
    Ok(!available_projects(config)?
        .iter()
        .any(|project| project.name == name))
}

fn refresh_project_cache(config: &mut Config) -> Result<()> {
    let discovered = expand_worktrees(discover_projects(&config.roots)?)?;
    let discovered_worktree_paths: HashSet<_> = discovered
        .iter()
        .filter(|project| project.is_worktree)
        .map(|project| &project.path)
        .collect();
    config.projects.retain(|project| {
        !project.is_worktree || discovered_worktree_paths.contains(&project.path)
    });
    config.cached_projects = discovered;
    let registered_paths: HashSet<_> = config
        .projects
        .iter()
        .map(|project| project.path.clone())
        .collect();
    config
        .cached_projects
        .retain(|project| !registered_paths.contains(&project.path));
    config
        .cached_projects
        .sort_by(|left, right| left.name.cmp(&right.name));
    let projects = config
        .projects
        .iter()
        .chain(config.cached_projects.iter())
        .cloned()
        .collect::<Vec<_>>();
    let metadata: HashMap<_, _> = projects
        .into_iter()
        .map(|project| {
            let status = if is_dirty(&project.path) {
                "dirty"
            } else {
                "clean"
            };
            (
                project.path.clone(),
                ProjectMetadata {
                    project,
                    status: status.to_owned(),
                    status_checked_at: unix_timestamp().unwrap_or_default(),
                },
            )
        })
        .collect();
    config.metadata = metadata;
    Ok(())
}

fn finalize_projects(mut projects: Vec<Project>) -> Result<Vec<Project>> {
    projects.sort_by(|left, right| left.name.cmp(&right.name));

    let mut names = HashMap::new();
    for project in &projects {
        if let Some(previous) = names.insert(&project.name, &project.path) {
            bail!(
                "project name collision for '{}': {} and {}; register one with 'devx project add <path> --name <alias>'",
                project.name,
                previous.display(),
                project.path.display()
            );
        }
    }
    Ok(projects)
}

fn expand_worktrees(projects: Vec<Project>) -> Result<Vec<Project>> {
    let known_paths: HashSet<_> = projects
        .iter()
        .map(|project| project.path.clone())
        .collect();
    let primary_projects = projects.clone();
    let mut expanded = projects;
    let mut seen_paths = known_paths.clone();
    for primary in &primary_projects {
        for worktree in git_worktrees(&primary.path)? {
            if !seen_paths.insert(worktree.path.clone()) {
                continue;
            }
            let name = worktree
                .path
                .file_name()
                .context("worktree has no directory name")?
                .to_string_lossy()
                .into_owned();
            expanded.push(Project {
                name,
                path: worktree.path,
                template_project: Some(primary.template_name().to_owned()),
                branch: worktree.branch,
                is_worktree: true,
            });
        }
    }
    for project in &mut expanded {
        if project.branch.is_none() {
            project.branch = git_branch(&project.path);
        }
    }
    rename_collisions(&mut expanded);
    Ok(expanded)
}

struct GitWorktree {
    path: PathBuf,
    branch: Option<String>,
}

fn git_worktrees(repository: &Path) -> Result<Vec<GitWorktree>> {
    let output = git_output(repository, ["worktree", "list", "--porcelain"])?;
    let mut worktrees = Vec::new();
    for block in output.split("\n\n") {
        let mut path = None;
        let mut branch = None;
        for line in block.lines() {
            if let Some(value) = line.strip_prefix("worktree ") {
                path = Some(PathBuf::from(value));
            }
            if let Some(value) = line.strip_prefix("branch refs/heads/") {
                branch = Some(value.to_owned());
            }
        }
        if let Some(path) = path {
            worktrees.push(GitWorktree { path, branch });
        }
    }
    Ok(worktrees)
}

fn git_branch(repository: &Path) -> Option<String> {
    git_output(repository, ["branch", "--show-current"])
        .ok()
        .filter(|branch| !branch.is_empty())
}

fn rename_collisions(projects: &mut [Project]) {
    let mut names = HashMap::new();
    for project in projects.iter() {
        *names.entry(project.name.clone()).or_insert(0_usize) += 1;
    }
    for project in projects.iter_mut() {
        if names[&project.name] > 1 {
            let context = if project.is_worktree {
                project.template_name().to_owned()
            } else {
                project_context(&project.path)
            };
            project.name = format!("{context}-{}", project.name);
        }
    }
}

fn project_context(path: &Path) -> String {
    let parent = path.parent();
    let directory = parent.and_then(Path::file_name).unwrap_or_default();
    if directory == ".worktrees" {
        return parent
            .and_then(Path::parent)
            .and_then(Path::file_name)
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
    }
    directory.to_string_lossy().into_owned()
}

fn discover_projects(roots: &[ScanRoot]) -> Result<Vec<Project>> {
    let mut discovered = Vec::new();
    for root in roots {
        discover_projects_in(&root.path, root, &mut discovered)?;
    }

    let mut basename_counts = HashMap::new();
    for (project, _) in &discovered {
        *basename_counts
            .entry(project.name.clone())
            .or_insert(0_usize) += 1;
    }
    for (project, root_name) in &mut discovered {
        if basename_counts[&project.name] > 1 {
            project.name = format!("{root_name}-{}", project.name);
        }
    }
    Ok(discovered.into_iter().map(|(project, _)| project).collect())
}

fn discover_projects_in(
    directory: &Path,
    root: &ScanRoot,
    projects: &mut Vec<(Project, String)>,
) -> Result<()> {
    if is_git_checkout(directory) {
        let name = directory
            .file_name()
            .context("Git checkout has no directory name")?
            .to_string_lossy()
            .into_owned();
        projects.push((
            Project {
                name,
                path: directory.to_owned(),
                template_project: None,
                branch: None,
                is_worktree: false,
            },
            root.name.clone(),
        ));
        return Ok(());
    }
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let path = entry.path();
        if path.file_name().is_some_and(|name| name == ".git") || !path.is_dir() {
            continue;
        }
        discover_projects_in(&path, root, projects)?;
    }
    Ok(())
}

fn is_git_checkout(path: &Path) -> bool {
    let git_path = path.join(".git");
    match fs::metadata(&git_path) {
        Ok(metadata) if metadata.is_dir() => true,
        Ok(_) => fs::read_to_string(&git_path)
            .ok()
            .and_then(|contents| {
                contents
                    .strip_prefix("gitdir: ")
                    .map(str::trim)
                    .map(str::to_owned)
            })
            .map(PathBuf::from)
            .map(|gitdir| {
                if gitdir.is_absolute() {
                    gitdir
                } else {
                    path.join(gitdir)
                }
            })
            .is_some_and(|gitdir| gitdir.is_dir()),
        Err(_) => false,
    }
}

fn worktree(command: WorktreeCommand, paths: &Paths) -> Result<()> {
    match command {
        WorktreeCommand::Create {
            project,
            branch,
            existing,
            name,
            no_editor,
            no_terminal,
        } => worktree_create(
            project,
            branch,
            name,
            existing,
            no_editor,
            no_terminal,
            paths,
        ),
        WorktreeCommand::Remove {
            project,
            force,
            yes,
        } => worktree_remove(&project, force, yes, paths),
    }
}

fn worktree_create(
    project: String,
    branch: String,
    name: Option<String>,
    existing: bool,
    no_editor: bool,
    no_terminal: bool,
    paths: &Paths,
) -> Result<()> {
    let mut config = load_config(paths)?;
    let available = available_projects(&config)?;
    let primary = get_project(&available, &project)?;
    if primary.template_project.is_some() {
        bail!("'{project}' is a worktree; create new worktrees from its primary project instead");
    }
    let root = primary
        .path
        .parent()
        .context("registered project has no parent directory")?
        .join(".worktrees")
        .join(&primary.name);
    validate_branch(&primary.path, &branch)?;
    let worktree_name = name.unwrap_or_else(|| default_worktree_name(&project, &branch));
    if !project_name_available(&config, &worktree_name)? {
        bail!(
            "a project named '{worktree_name}' is already registered; use --name to choose an alias"
        );
    }
    let destination = root.join(worktree_directory_name(&branch));
    if destination.exists() {
        bail!("worktree path already exists: {}", destination.display());
    }

    let created_local_branch = if existing {
        let local_ref = format!("refs/heads/{branch}");
        let origin_ref = format!("refs/remotes/origin/{branch}");
        let local_exists = git_ref_exists(&primary.path, &local_ref)?;
        let origin_exists = git_ref_exists(&primary.path, &origin_ref)?;
        if !local_exists && !origin_exists {
            bail!(
                "branch '{branch}' must exist locally as '{branch}' or on 'origin/{branch}'; fetch origin or create the branch first"
            );
        }
        println!("Creating worktree at {}...", destination.display());
        let destination_arg = destination.to_string_lossy();
        if local_exists {
            run_git_vec(
                &primary.path,
                &["worktree", "add", &destination_arg, &branch],
            )?;
            false
        } else {
            let remote_ref = format!("origin/{branch}");
            run_git_vec(
                &primary.path,
                &[
                    "worktree",
                    "add",
                    "-b",
                    &branch,
                    "--track",
                    &destination_arg,
                    &remote_ref,
                ],
            )?;
            true
        }
    } else {
        println!("Fetching origin for worktree {worktree_name}...");
        let default_branch = fetch_default_branch(&primary.path)?;
        update_primary_default_branch(&primary.path, &default_branch)?;
        println!("Creating worktree at {}...", destination.display());
        run_git(
            &primary.path,
            [
                "worktree",
                "add",
                "--no-track",
                "-b",
                &branch,
                &destination.to_string_lossy(),
                &format!("origin/{default_branch}"),
            ],
        )?;
        true
    };
    config.projects.push(Project {
        name: worktree_name.clone(),
        path: destination.clone(),
        template_project: Some(primary.template_name().to_owned()),
        branch: Some(branch.clone()),
        is_worktree: true,
    });
    config
        .projects
        .sort_by(|left, right| left.name.cmp(&right.name));
    if let Err(error) = save_config(paths, &config) {
        let residual =
            rollback_created_worktree(&primary.path, &destination, &branch, created_local_branch);
        if residual.is_empty() {
            if created_local_branch {
                bail!(
                    "worktree registration failed: {error}; the new worktree and local branch were rolled back"
                );
            }
            bail!(
                "worktree registration failed: {error}; the new worktree was rolled back and the existing local branch was preserved"
            );
        }
        bail!(
            "worktree registration failed: {error}; rollback incomplete, remaining Git state: {}",
            residual.join(", ")
        );
    }
    refresh_project_status(&mut config, &destination)?;
    save_cache(paths, &config)?;
    println!(
        "Created and registered {worktree_name}\n  {}",
        destination.display()
    );
    if !no_editor {
        launch_after_mutation(&config.launchers.editor, &destination, "editor");
    }
    if !no_terminal {
        launch_terminal_after_mutation(&config, &destination);
    }
    Ok(())
}

fn git_ref_exists(repository: &Path, reference: &str) -> Result<bool> {
    let output = Command::new("git")
        .args(["show-ref", "--verify", "--quiet", reference])
        .current_dir(repository)
        .output()
        .context("could not start git")?;
    match output.status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => bail!(
            "git failed in {}: {}",
            repository.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        ),
    }
}

fn rollback_created_worktree(
    primary: &Path,
    destination: &Path,
    branch: &str,
    delete_branch: bool,
) -> Vec<String> {
    let mut residual = Vec::new();
    if Command::new("git")
        .args(["worktree", "remove", "--force"])
        .arg(destination)
        .current_dir(primary)
        .status()
        .map_or(true, |status| !status.success())
    {
        residual.push(format!("worktree at {}", destination.display()));
    }
    if delete_branch
        && Command::new("git")
            .args(["branch", "-D", branch])
            .current_dir(primary)
            .status()
            .map_or(true, |status| !status.success())
    {
        residual.push(format!("local branch '{branch}'"));
    }
    residual
}

fn worktree_remove(name: &str, force: bool, yes: bool, paths: &Paths) -> Result<()> {
    let mut config = load_config(paths)?;
    let available = available_projects(&config)?;
    let worktree = get_project(&available, name)?;
    let explicitly_registered = config
        .projects
        .iter()
        .any(|project| project.path == worktree.path);
    if !worktree.is_worktree {
        bail!("'{name}' is not a worktree; devx only removes worktrees");
    }
    let dirty = is_dirty(&worktree.path);
    if dirty && !force {
        bail!("'{name}' has uncommitted changes; rerun with --force to remove it");
    }
    let consequence = if force && dirty {
        "Uncommitted changes will be discarded"
    } else {
        "The worktree directory will be removed"
    };
    if !confirm_destructive(
        &format!(
            "Remove worktree '{name}' at {}? {consequence}",
            worktree.path.display()
        ),
        yes,
    )? {
        println!("Worktree was not removed.");
        return Ok(());
    }
    let primary_name = worktree.template_name();
    if !worktree.path.exists() {
        config
            .projects
            .retain(|project| project.path != worktree.path);
        config
            .cached_projects
            .retain(|project| project.path != worktree.path);
        save_config(paths, &config).with_context(|| {
            format!(
                "worktree directory is already missing, but its devx registration could not be removed: {}",
                worktree.path.display()
            )
        })?;
        config.metadata.remove(&worktree.path);
        save_cache(paths, &config)?;
        println!(
            "Removed stale worktree registration {name}\n  Directory was already missing: {}",
            worktree.path.display()
        );
        return Ok(());
    }
    let primary = available
        .iter()
        .find(|project| project.name == primary_name && !project.is_worktree)
        .with_context(|| format!("cannot find primary project '{primary_name}'"))?;
    let mut arguments = vec!["worktree", "remove"];
    if force {
        arguments.push("--force");
    }
    arguments.push(
        worktree
            .path
            .to_str()
            .context("worktree path is not UTF-8")?,
    );
    run_git_vec(&primary.path, &arguments)?;
    config
        .projects
        .retain(|project| project.path != worktree.path);
    config
        .cached_projects
        .retain(|project| project.path != worktree.path);
    if let Err(error) = save_config(paths, &config) {
        let recovery = if explicitly_registered {
            format!("devx project remove {name} --yes")
        } else {
            "devx project refresh".to_owned()
        };
        bail!(
            "Git worktree '{name}' was removed from {}, but its devx registration remains because configuration could not be saved: {error}\n  Recover with: {recovery}",
            worktree.path.display()
        );
    }
    config.metadata.remove(&worktree.path);
    save_cache(paths, &config)?;
    println!("Removed worktree {name}\n  {}", worktree.path.display());
    match &worktree.branch {
        Some(branch) if std::io::stdin().is_terminal() => {
            if confirm_destructive(
                &format!("Delete local branch '{branch}'? Remote branches are untouched"),
                false,
            )? {
                let deletion = if force { "-D" } else { "-d" };
                let output = Command::new("git")
                    .args(["branch", deletion, branch])
                    .current_dir(&primary.path)
                    .output()
                    .context("could not start git branch deletion")?;
                if output.status.success() {
                    println!("Deleted local branch {branch}. Remote branches were untouched.");
                } else {
                    println!(
                        "Local branch '{branch}' was retained: {}\n  To discard an unmerged local branch explicitly: git -C {} branch -D {}",
                        String::from_utf8_lossy(&output.stderr).trim(),
                        primary.path.display(),
                        branch
                    );
                }
            } else {
                println!("Local branch '{branch}' was retained. Remote branches were untouched.");
            }
        }
        Some(branch) => {
            println!("Local branch '{branch}' was retained. Remote branches were untouched.")
        }
        None => println!("Worktree was detached; no local branch deletion was offered."),
    }
    Ok(())
}

fn launch_after_mutation(template: &[String], path: &Path, kind: &str) {
    if let Err(error) = launch(template, path, kind) {
        eprintln!(
            "warning: {kind} launch failed after the mutation completed: {error}\n  Open manually: {}",
            path.display()
        );
    }
}

fn launch_terminal_after_mutation(config: &Config, path: &Path) {
    if config.workspace.enabled {
        let project = Project {
            name: path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| "worktree".to_owned()),
            path: path.to_owned(),
            template_project: None,
            branch: None,
            is_worktree: true,
        };
        if let Err(error) = launch_workspace(config, &project) {
            eprintln!(
                "warning: terminal workspace launch failed after the mutation completed: {error}\n  Open manually: {}",
                path.display()
            );
        }
    } else {
        launch_after_mutation(&config.launchers.terminal, path, "terminal");
    }
}

fn open(args: OpenArgs, paths: &Paths) -> Result<()> {
    let config = load_config(paths)?;
    let projects = available_projects(&config)?;
    let project = get_project(&projects, &args.name)?;
    launch_profile(&config, project, &args.profile)?;
    let mut config = config;
    refresh_project_status(&mut config, &project.path)?;
    save_cache(paths, &config)?;
    Ok(())
}

#[derive(Debug)]
struct BranchListing {
    repository: PathBuf,
    current: Option<String>,
    local: Vec<String>,
    origin: Vec<String>,
}

fn branches(args: BranchesArgs, paths: &Paths) -> Result<()> {
    let repository = resolve_repository(args.project.as_deref(), paths)?;
    let listing = list_branches(&repository, args.fetch)?;
    if args.json {
        println!("{}", branches_json(&listing));
    } else {
        print!("{}", format_branch_listing(&listing));
    }
    Ok(())
}

fn resolve_repository(project: Option<&str>, paths: &Paths) -> Result<PathBuf> {
    let Some(project) = project else {
        return git_toplevel(Path::new("."));
    };
    let candidate = expand_home_path(project)?;
    if candidate.exists() && !candidate.is_dir() {
        bail!("'{project}' is not a directory");
    }
    if candidate.is_dir()
        && let Ok(repository) = git_toplevel(&candidate)
    {
        return Ok(repository);
    }
    let config = load_config(paths).with_context(|| {
        format!(
            "'{project}' is not a Git repository and configuration could not be loaded; pass a path to a Git repository"
        )
    })?;
    let projects = available_projects(&config)?;
    let resolved = get_project(&projects, project)?;
    git_toplevel(&resolved.path).with_context(|| {
        format!(
            "registered project '{project}' is not a Git repository: {}",
            resolved.path.display()
        )
    })
}

fn git_toplevel(path: &Path) -> Result<PathBuf> {
    let toplevel = git_output(path, ["rev-parse", "--show-toplevel"])
        .with_context(|| format!("{} is not inside a Git repository", path.display()))?;
    fs::canonicalize(&toplevel)
        .with_context(|| format!("cannot resolve repository path {toplevel}"))
}

fn list_branches(repository: &Path, fetch: bool) -> Result<BranchListing> {
    if fetch {
        if git_output(repository, ["remote", "get-url", "origin"]).is_err() {
            bail!(
                "repository {} has no 'origin' remote to fetch",
                repository.display()
            );
        }
        run_git(repository, ["fetch", "--prune", "origin"])
            .with_context(|| format!("could not fetch origin for {}", repository.display()))?;
    }
    let refs = git_output(
        repository,
        [
            "for-each-ref",
            "--format=%(refname)%09%(symref)",
            "refs/heads",
            "refs/remotes/origin",
        ],
    )
    .with_context(|| format!("could not list branches in {}", repository.display()))?;
    let mut local = BTreeSet::new();
    let mut origin = BTreeSet::new();
    for line in refs.lines() {
        let (reference, symref) = line.split_once('\t').unwrap_or((line, ""));
        if let Some(branch) = reference.strip_prefix("refs/heads/") {
            local.insert(branch.to_owned());
        } else if let Some(branch) = reference.strip_prefix("refs/remotes/origin/")
            && symref.is_empty()
            && branch != "HEAD"
        {
            origin.insert(branch.to_owned());
        }
    }
    Ok(BranchListing {
        repository: repository.to_owned(),
        current: git_branch(repository),
        local: local.into_iter().collect(),
        origin: origin.into_iter().collect(),
    })
}

fn format_branch_listing(listing: &BranchListing) -> String {
    let mut output = format!("{}\nLocal\n", listing.repository.display());
    for branch in &listing.local {
        let marker = if listing.current.as_deref() == Some(branch) {
            "*"
        } else {
            " "
        };
        output.push_str(&format!("{marker} {branch}\n"));
    }
    output.push_str("Origin\n");
    for branch in &listing.origin {
        output.push_str(&format!("  {branch}\n"));
    }
    output
}

fn branches_json(listing: &BranchListing) -> String {
    let current = listing
        .current
        .as_deref()
        .map_or_else(|| "null".to_owned(), json_string);
    let list = |branches: &[String]| {
        branches
            .iter()
            .map(|branch| json_string(branch))
            .collect::<Vec<_>>()
            .join(",")
    };
    format!(
        "{{\"repository\":{},\"current\":{},\"local\":[{}],\"origin\":[{}]}}",
        json_string(&listing.repository.display().to_string()),
        current,
        list(&listing.local),
        list(&listing.origin)
    )
}

fn json_string(value: &str) -> String {
    use std::fmt::Write as _;

    let mut escaped = String::with_capacity(value.len() + 2);
    escaped.push('"');
    for character in value.chars() {
        match character {
            '"' => escaped.push_str("\\\""),
            '\\' => escaped.push_str("\\\\"),
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            '\t' => escaped.push_str("\\t"),
            character if character < ' ' => {
                write!(escaped, "\\u{:04x}", character as u32).ok();
            }
            character => escaped.push(character),
        }
    }
    escaped.push('"');
    escaped
}

fn launch_profile(config: &Config, project: &Project, profile_id: &str) -> Result<()> {
    if let Some(profile) = config
        .launchers
        .profiles
        .iter()
        .find(|profile| profile.id == profile_id)
    {
        return launch(&profile.command, &project.path, &profile.name);
    }
    match profile_id {
        "terminal" => launch_terminal(config, &project.path),
        "workspace" => launch_workspace(config, project),
        "config-editor" => launch(
            &config.launchers.config_editor,
            &project.path,
            "configuration editor",
        ),
        "editor-terminal" => {
            launch(&config.launchers.editor, &project.path, "editor")?;
            launch_terminal(config, &project.path)
        }
        "editor-workspace" => {
            launch(&config.launchers.editor, &project.path, "editor")?;
            launch_workspace(config, project)
        }
        _ => {
            let valid = config
                .launchers
                .profiles
                .iter()
                .map(|profile| profile.id.as_str())
                .chain(BUILTIN_PROFILES)
                .collect::<Vec<_>>()
                .join(", ");
            bail!("unknown opening profile '{profile_id}'; choose one of: {valid}")
        }
    }
}

fn workspace(args: WorkspaceArgs, paths: &Paths) -> Result<()> {
    let mut config = load_config(paths)?;
    if args.configure {
        configure_workspace(&mut config)?;
        save_config(paths, &config)?;
        println!("Updated workspace settings.");
        return Ok(());
    }
    let name = args
        .name
        .context("provide a project name or use --configure")?;
    let projects = available_projects(&config)?;
    let project = get_project(&projects, &name)?;
    launch_workspace(&config, project)
}

fn configure_workspace(config: &mut Config) -> Result<()> {
    let enabled = Confirm::new()
        .with_prompt("Use the terminal workspace by default from devx pick?")
        .default(config.workspace.enabled)
        .interact()?;
    config.workspace.enabled = enabled;
    if !enabled {
        println!("Picker selections will use normal terminal opens.");
        return Ok(());
    }
    let current = config.workspace.vcs.join(" ");
    let command: String = Input::new()
        .with_prompt(format!(
            "VCS command for the workspace (current: {})",
            config.workspace.vcs.join(" ")
        ))
        .default(current)
        .interact_text()?;
    let command: Vec<String> = command.split_whitespace().map(str::to_owned).collect();
    if command.is_empty() {
        bail!("workspace VCS command cannot be empty");
    }
    config.workspace.vcs = command;
    let terminal = launcher_application(&config.launchers.terminal).unwrap_or("custom");
    if terminal == "Ghostty" {
        println!("Ghostty workspace\n  Native split: shell left, VCS right.");
    } else if command_exists("tmux")
        && config
            .launchers
            .terminal
            .iter()
            .any(|argument| argument.contains("{command}"))
    {
        println!("{terminal} workspace\n  tmux split: shell left, VCS right.");
    } else {
        println!(
            "{terminal} workspace\n  Normal terminal fallback.\n  Add {{command}} to its launcher and install tmux for splits."
        );
    }
    Ok(())
}

fn launch_workspace(config: &Config, project: &Project) -> Result<()> {
    if !config.workspace.enabled {
        return launch_terminal(config, &project.path);
    }
    let vcs = config
        .workspace
        .vcs
        .first()
        .context("workspace VCS command is empty")?;
    let ghostty = launcher_application(&config.launchers.terminal) == Some("Ghostty");
    if !ghostty && !command_exists(vcs) {
        println!("Workspace VCS is unavailable\n  {vcs}\n\nOpening a normal terminal instead.");
        return launch_terminal(config, &project.path);
    }
    if ghostty {
        return launch_ghostty_workspace(
            &project.path,
            &vcs_command(&config.workspace.vcs),
            config.launchers.ghostty_tabs,
        );
    }
    if command_exists("tmux")
        && config
            .launchers
            .terminal
            .iter()
            .any(|argument| argument.contains("{command}"))
    {
        return launch_tmux_workspace(
            &config.launchers.terminal,
            &project.path,
            &vcs_command(&config.workspace.vcs),
        );
    }
    println!(
        "Terminal workspace is unavailable\n  Configure a terminal launcher with {{command}} to use tmux.\n\nOpening a normal terminal instead."
    );
    launch_terminal(config, &project.path)
}

fn launch_terminal(config: &Config, path: &Path) -> Result<()> {
    if config.launchers.ghostty_tabs
        && launcher_application(&config.launchers.terminal) == Some("Ghostty")
    {
        return launch_ghostty_tab(path);
    }
    launch(&config.launchers.terminal, path, "terminal")
}

fn launch_ghostty_tab(path: &Path) -> Result<()> {
    let working_directory = apple_script_quote(&path.to_string_lossy());
    launch_ghostty_surface(
        &format!("set initial working directory of config to {working_directory}"),
        None,
        "Ghostty tab",
    )
}

fn launch_ghostty_command_tab(command: &str) -> Result<()> {
    launch_ghostty_surface(
        "set initial working directory of config to (POSIX path of (path to home folder))",
        Some(command),
        "Ghostty tab command",
    )
}

fn launch_ghostty_surface(configuration: &str, command: Option<&str>, kind: &str) -> Result<()> {
    let command_configuration = command
        .map(|value| {
            format!(
                "\n           set command of config to {}",
                apple_script_quote(value)
            )
        })
        .unwrap_or_default();
    let script = format!(
        "tell application \"Ghostty\"\n\
           set config to new surface configuration\n\
           {configuration}{command_configuration}\n\
           if (count of windows) > 0 then\n\
             new tab in front window with configuration config\n\
           else\n\
             new window with configuration config\n\
           end if\n\
           activate\n\
         end tell"
    );
    let output = Command::new("osascript")
        .args(["-e", &script])
        .output()
        .with_context(|| format!("could not start osascript for {kind}"))?;
    if output.status.success() {
        Ok(())
    } else {
        bail!(
            "{kind} failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )
    }
}

fn vcs_command(vcs: &[String]) -> String {
    vcs.iter()
        .map(|argument| shell_quote(argument))
        .collect::<Vec<_>>()
        .join(" ")
}

fn launch_ghostty_workspace(path: &Path, vcs: &str, use_tab: bool) -> Result<()> {
    let script = ghostty_workspace_script(path, &ghostty_vcs_command(vcs), use_tab);
    let output = Command::new("osascript")
        .args(["-e", &script])
        .output()
        .context("could not start osascript for Ghostty workspace")?;
    if output.status.success() {
        Ok(())
    } else {
        bail!(
            "Ghostty workspace failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )
    }
}

fn ghostty_vcs_command(vcs: &str) -> String {
    format!("zsh -ilc {}", shell_quote(vcs))
}

fn ghostty_workspace_script(path: &Path, vcs: &str, use_tab: bool) -> String {
    let working_directory = apple_script_quote(&path.to_string_lossy());
    let command = apple_script_quote(vcs);
    let open_surface = if use_tab {
        "if (count of windows) > 0 then\n\
             set target_window to front window\n\
             set initial to new tab in target_window with configuration initial_config\n\
           else\n\
             set target_window to new window with configuration initial_config\n\
             set initial to selected tab of target_window\n\
           end if"
    } else {
        "set target_window to new window with configuration initial_config\n\
           set initial to selected tab of target_window"
    };
    format!(
        "tell application \"Ghostty\"\n\
           set initial_config to new surface configuration\n\
           set initial working directory of initial_config to {working_directory}\n\
           {open_surface}\n\
           split (focused terminal of initial) direction right with configuration {{initial working directory:{working_directory}, command:{command}}}\n\
           activate\n\
         end tell"
    )
}

fn launch_tmux_workspace(terminal: &[String], path: &Path, vcs: &str) -> Result<()> {
    let command = format!(
        "tmux new-session -A -s devx -c {} \\; split-window -h -c {} '{}' \\; select-pane -L",
        shell_quote(&path.to_string_lossy()),
        shell_quote(&path.to_string_lossy()),
        vcs
    );
    launch_command(terminal, &command, "terminal workspace")
}

fn apple_script_quote(value: &str) -> String {
    format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
}

fn config(command: ConfigCommand, paths: &Paths) -> Result<()> {
    let app = load_config(paths)?;
    match command {
        ConfigCommand::Apply { project, yes } => config_apply(paths, &project, yes),
        ConfigCommand::Search { project, query } => config_search(paths, &project, &query),
        ConfigCommand::List { project } => {
            let projects = available_projects(&app)?;
            let registered = get_project(&projects, &project)?;
            let mut files = configured_overlay_destinations(paths, &app, registered)?;
            files.sort();
            if files.is_empty() {
                println!(
                    "No overlay files configured\n  {}",
                    registered.template_name()
                );
            } else {
                for file in files {
                    println!("{}", file.display());
                }
            }
            Ok(())
        }
        ConfigCommand::GlobalAdd => config_global_add(paths),
    }
}

fn config_search(paths: &Paths, project: &str, query: &str) -> Result<()> {
    let config = load_config(paths)?;
    let projects = available_projects(&config)?;
    let registered = get_project(&projects, project)?;
    let files: Vec<_> = configured_overlay_destinations(paths, &config, registered)?
        .into_iter()
        .flat_map(|destination| {
            [
                registered.path.join(&destination),
                paths.global_overlays_dir().join(&destination),
                paths
                    .overlays_dir(registered.template_name())
                    .join(&destination),
            ]
        })
        .filter(|path| path.exists())
        .collect();
    if files.is_empty() {
        bail!("no mapped configuration files found for {project}");
    }
    let output = Command::new("rg")
        .args([
            "--ignore-case",
            "--line-number",
            "--with-filename",
            "--color",
            "always",
            query,
        ])
        .args(&files)
        .output()
        .context("could not start rg; install it with 'brew install ripgrep'")?;
    if output.status.code() == Some(1) {
        println!("No matches for '{query}'.");
        return Ok(());
    }
    if !output.status.success() {
        bail!(
            "rg failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    print!("{}", String::from_utf8_lossy(&output.stdout));
    Ok(())
}

fn config_apply(paths: &Paths, project: &str, yes: bool) -> Result<()> {
    let config = load_config(paths)?;
    let projects = available_projects(&config)?;
    let registered = get_project(&projects, project)?;
    let destinations = configured_overlay_destinations(paths, &config, registered)?;
    if destinations.is_empty() {
        bail!(
            "no global or project overlay files found for {project}; run 'devx config global-add' or 'devx project setup {project}'"
        );
    }

    let checkout_root = fs::canonicalize(&registered.path)
        .with_context(|| format!("cannot access checkout {}", registered.path.display()))?;
    let mut changes = Vec::new();
    for relative_path in destinations {
        let destination = registered.path.join(&relative_path);
        ensure_within_checkout(&checkout_root, &destination, &registered.path)?;
        let old = fs::read_to_string(&destination)
            .with_context(|| format!("cannot read base configuration {}", destination.display()))?;
        let global = paths.global_overlays_dir().join(&relative_path);
        let project_overlay = paths
            .overlays_dir(registered.template_name())
            .join(&relative_path);
        let new = merge_config_file(&destination, &old, &global, &project_overlay)?;
        if new != old {
            let diff = TextDiff::from_lines(&old, &new)
                .unified_diff()
                .header(&destination.display().to_string(), "merged overlay")
                .to_string();
            changes.push(OverlayChange {
                identity: file_identity(&destination)?,
                destination,
                old,
                new,
                diff,
            });
        }
    }
    if changes.is_empty() {
        println!("No configuration changes.");
        return Ok(());
    }
    println!(
        "Previewing {} configuration change(s) for {project}.",
        changes.len()
    );
    for change in &changes {
        print!("{}", change.diff);
    }
    if !confirm_destructive(
        &format!("Apply {} configuration change(s)?", changes.len()),
        yes,
    )? {
        println!("No files changed.");
        return Ok(());
    }
    let change_count = changes.len();
    write_config_batch(&checkout_root, &registered.path, changes)?;
    println!("Applied {change_count} configuration change(s) for {project}.");
    Ok(())
}

fn copy_global_files(paths: &Paths, project: &str, files: &[PathBuf]) -> Result<()> {
    if files.is_empty() {
        return Ok(());
    }
    let config = load_config(paths)?;
    let projects = available_projects(&config)?;
    let checkout = get_project(&projects, project)?;
    let mut copied = 0;
    let mut skipped = 0;
    for relative_path in files {
        validate_relative(relative_path, "global copy file")?;
        if is_under_src(relative_path) {
            bail!(
                "global copy file must be outside src: {}",
                relative_path.display()
            );
        }
        let source = paths.global_overlays_dir().join(relative_path);
        let source_metadata = fs::symlink_metadata(&source)
            .with_context(|| format!("cannot inspect global copy file {}", source.display()))?;
        if source_metadata.file_type().is_symlink() || !source_metadata.file_type().is_file() {
            bail!(
                "global copy source is not a regular file: {}",
                source.display()
            );
        }
        let destination = checkout.path.join(relative_path);
        validate_path_components(&checkout.path, &destination, true, "global copy")?;
        if destination.exists() {
            skipped += 1;
            continue;
        }
        let parent = destination
            .parent()
            .context("global copy destination has no parent")?;
        fs::create_dir_all(parent)?;
        validate_path_components(&checkout.path, &destination, true, "global copy")?;
        if destination.exists() {
            skipped += 1;
            continue;
        }
        let temporary = temporary_path(&destination, "copy");
        let result = (|| -> Result<()> {
            let contents = fs::read(&source)
                .with_context(|| format!("cannot read global copy file {}", source.display()))?;
            create_temporary_file(&temporary, &contents)?;
            fs::rename(&temporary, &destination)?;
            sync_directory(parent)?;
            Ok(())
        })();
        if let Err(error) = result {
            remove_file_report(&temporary);
            return Err(error)
                .with_context(|| format!("cannot copy global file {}", relative_path.display()));
        }
        copied += 1;
    }
    println!("Copied {copied} global file(s); skipped {skipped} existing file(s).");
    Ok(())
}

fn configured_overlay_destinations(
    paths: &Paths,
    config: &Config,
    project: &Project,
) -> Result<Vec<PathBuf>> {
    let mut destinations: BTreeSet<PathBuf> = config
        .managed_files
        .iter()
        .filter(|file| file.project == project.template_name())
        .map(|file| file.destination.clone())
        .collect();
    let global_directory = paths.global_overlays_dir();
    if global_directory.is_dir() {
        destinations.extend(discover_config_files(&global_directory)?);
    }

    // A global overlay is reusable, but only when the selected checkout has its base file.
    Ok(destinations
        .into_iter()
        .filter(|destination| project.path.join(destination).is_file())
        .collect())
}

fn ensure_within_checkout(checkout_root: &Path, destination: &Path, checkout: &Path) -> Result<()> {
    if fs::symlink_metadata(destination)
        .with_context(|| {
            format!(
                "cannot inspect base configuration {}",
                destination.display()
            )
        })?
        .file_type()
        .is_symlink()
    {
        bail!(
            "managed configuration {} is a symlink; refusing to replace it",
            destination.display()
        );
    }
    let parent = destination
        .parent()
        .context("managed configuration has no parent")?;
    validate_path_components(checkout, parent, false, "managed configuration")?;
    let canonical_parent = fs::canonicalize(parent).with_context(|| {
        format!(
            "cannot access base configuration parent {}",
            parent.display()
        )
    })?;
    if !canonical_parent.starts_with(checkout_root) {
        bail!(
            "managed configuration {} resolves outside checkout {}",
            destination.display(),
            checkout.display()
        );
    }
    let canonical_destination = fs::canonicalize(destination)
        .with_context(|| format!("cannot access base configuration {}", destination.display()))?;
    if canonical_destination.starts_with(checkout_root) {
        Ok(())
    } else {
        bail!(
            "managed configuration {} resolves outside checkout {}",
            destination.display(),
            checkout.display()
        );
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct FileIdentity {
    device: u64,
    inode: u64,
}

struct FileSnapshot {
    identity: FileIdentity,
    contents: Vec<u8>,
}

fn file_identity(path: &Path) -> Result<FileIdentity> {
    #[cfg(unix)]
    use std::os::unix::fs::MetadataExt;

    let metadata = fs::symlink_metadata(path)
        .with_context(|| format!("cannot inspect configuration {}", path.display()))?;
    if metadata.file_type().is_symlink() || !metadata.file_type().is_file() {
        bail!("configuration is not a regular file: {}", path.display());
    }
    #[cfg(unix)]
    return Ok(FileIdentity {
        device: metadata.dev(),
        inode: metadata.ino(),
    });
    #[cfg(not(unix))]
    Ok(FileIdentity {
        device: metadata.len(),
        inode: metadata
            .modified()?
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos() as u64,
    })
}

struct OverlayChange {
    destination: PathBuf,
    old: String,
    new: String,
    diff: String,
    identity: FileIdentity,
}

struct StagedConfig {
    destination: PathBuf,
    original: Vec<u8>,
    permissions: fs::Permissions,
    temporary: PathBuf,
}

static TEMPORARY_SEQUENCE: AtomicUsize = AtomicUsize::new(0);

fn create_temporary_file(path: &Path, contents: &[u8]) -> Result<()> {
    #[cfg(unix)]
    use std::os::unix::fs::OpenOptionsExt;

    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o600);
    let mut file = options
        .open(path)
        .with_context(|| format!("cannot create temporary file {}", path.display()))?;
    if let Err(error) = file.write_all(contents) {
        let cleanup = remove_file_report(path);
        return Err(error)
            .with_context(|| format!("cannot write temporary file {}; {cleanup}", path.display()));
    }
    if let Err(error) = file.sync_all() {
        drop(file);
        let cleanup = remove_file_report(path);
        return Err(error).with_context(|| {
            format!(
                "cannot synchronize temporary file {}; {cleanup}",
                path.display()
            )
        });
    }
    Ok(())
}

fn sync_directory(path: &Path) -> Result<()> {
    fs::File::open(path)
        .and_then(|directory| directory.sync_all())
        .with_context(|| format!("cannot synchronize directory {}", path.display()))
}

fn remove_file_report(path: &Path) -> String {
    match fs::remove_file(path) {
        Ok(()) => format!("removed temporary file {}", path.display()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            format!("temporary file {} was already absent", path.display())
        }
        Err(error) => format!(
            "could not remove temporary file {}: {error}",
            path.display()
        ),
    }
}

fn temporary_path(destination: &Path, label: &str) -> PathBuf {
    destination.with_file_name(format!(
        ".devx-{label}-{}-{}.tmp",
        std::process::id(),
        TEMPORARY_SEQUENCE.fetch_add(1, Ordering::Relaxed)
    ))
}

fn validate_overlay_change(
    checkout_root: &Path,
    checkout: &Path,
    change: &OverlayChange,
) -> Result<()> {
    ensure_within_checkout(checkout_root, &change.destination, checkout)?;
    if file_identity(&change.destination)? != change.identity {
        bail!(
            "configuration identity changed after preview: {}",
            change.destination.display()
        );
    }
    let current = fs::read_to_string(&change.destination).with_context(|| {
        format!(
            "cannot re-read configuration {}",
            change.destination.display()
        )
    })?;
    if current != change.old {
        bail!(
            "configuration content changed after preview: {}",
            change.destination.display()
        );
    }
    Ok(())
}

fn write_config_batch(
    checkout_root: &Path,
    checkout: &Path,
    changes: Vec<OverlayChange>,
) -> Result<()> {
    let mut staged = Vec::new();
    for (index, change) in changes.iter().enumerate() {
        validate_overlay_change(checkout_root, checkout, change)?;
        let temporary = temporary_path(&change.destination, &index.to_string());
        let result = (|| -> Result<()> {
            create_temporary_file(&temporary, change.new.as_bytes()).with_context(|| {
                format!(
                    "cannot stage configuration {}",
                    change.destination.display()
                )
            })?;
            let metadata = fs::metadata(&change.destination).with_context(|| {
                format!("cannot read metadata for {}", change.destination.display())
            })?;
            fs::set_permissions(&temporary, metadata.permissions()).with_context(|| {
                format!(
                    "cannot preserve permissions for {}",
                    change.destination.display()
                )
            })?;
            fs::File::open(&temporary)?.sync_all()?;
            staged.push(StagedConfig {
                destination: change.destination.clone(),
                original: change.old.as_bytes().to_vec(),
                permissions: metadata.permissions(),
                temporary: temporary.clone(),
            });
            Ok(())
        })();
        if let Err(error) = result {
            let mut cleanup = vec![remove_file_report(&temporary)];
            cleanup.extend(cleanup_staged_config(&staged));
            return Err(error).context(format!("staging cleanup: {}", cleanup.join("; ")));
        }
    }

    for change in &changes {
        if let Err(error) = validate_overlay_change(checkout_root, checkout, change) {
            let cleanup = cleanup_staged_config(&staged);
            return Err(error).context(format!("staging cleanup: {}", cleanup.join("; ")));
        }
    }

    let mut applied = Vec::new();
    while !staged.is_empty() {
        let staged_file = staged.remove(0);
        let change = changes
            .iter()
            .find(|change| change.destination == staged_file.destination)
            .context("staged configuration lost its preview record")?;
        if let Err(error) = validate_overlay_change(checkout_root, checkout, change) {
            let rollback = rollback_config_batch(&applied);
            let mut cleanup = vec![remove_file_report(&staged_file.temporary)];
            cleanup.extend(cleanup_staged_config(&staged));
            bail!(
                "{error}; rollback failures: {}; staging cleanup: {}",
                rollback.join(", "),
                cleanup.join("; ")
            );
        }
        if let Err(error) = fs::rename(&staged_file.temporary, &staged_file.destination) {
            let rollback = rollback_config_batch(&applied);
            let mut cleanup = vec![remove_file_report(&staged_file.temporary)];
            cleanup.extend(cleanup_staged_config(&staged));
            let restored = if rollback.is_empty() {
                "all prior destinations restored".to_owned()
            } else {
                format!("could not restore {}", rollback.join(", "))
            };
            bail!(
                "cannot apply configuration {}: {error}; {restored}; cleanup: {}",
                staged_file.destination.display(),
                cleanup.join("; ")
            );
        }
        applied.push(staged_file);
        if let Err(error) = sync_directory(
            applied
                .last()
                .context("applied configuration was not recorded")?
                .destination
                .parent()
                .context("configuration has no parent")?,
        ) {
            let rollback = rollback_config_batch(&applied);
            let cleanup = cleanup_staged_config(&staged);
            bail!(
                "configuration replacement completed but directory synchronization failed: {error}; rollback failures: {}; staging cleanup: {}",
                rollback.join(", "),
                cleanup.join("; ")
            );
        }
    }
    Ok(())
}

fn cleanup_staged_config(staged: &[StagedConfig]) -> Vec<String> {
    staged
        .iter()
        .map(|file| remove_file_report(&file.temporary))
        .collect()
}

fn rollback_config_batch(applied: &[StagedConfig]) -> Vec<String> {
    let mut failures = Vec::new();
    for file in applied.iter().rev() {
        let temporary = temporary_path(&file.destination, "rollback");
        let result = (|| -> Result<()> {
            create_temporary_file(&temporary, &file.original)?;
            fs::set_permissions(&temporary, file.permissions.clone())?;
            fs::File::open(&temporary)?.sync_all()?;
            fs::rename(&temporary, &file.destination)?;
            sync_directory(
                file.destination
                    .parent()
                    .context("configuration has no parent")?,
            )?;
            Ok(())
        })();
        if result.is_err() {
            remove_file_report(&temporary);
            failures.push(file.destination.display().to_string());
        }
    }
    failures
}

fn project_setup(project: Option<String>, paths: &Paths) -> Result<()> {
    let mut config = load_config(paths)?;
    let available = available_projects(&config)?;
    if available.is_empty() {
        println!(
            "No projects are available. Run: devx project add-root <path>, devx project add <path>, or devx setup"
        );
        return Ok(());
    }
    require_fzf()?;
    let project = match project {
        Some(project) => project,
        None => {
            let projects: Vec<_> = available
                .iter()
                .filter(|project| project.template_project.is_none())
                .collect();
            let Some(project) =
                select_project_cached("Choose a project", &projects, &config.metadata)?
            else {
                return Ok(());
            };
            project
        }
    };
    let selected = get_project(&available, &project)?;
    if selected.template_project.is_some() {
        bail!("'{project}' is a worktree; configure overlays from its primary project instead");
    }
    println!(
        "Discovering supported configuration files in {}...",
        selected.path.display()
    );
    let candidates = discover_config_files(&selected.path)?;
    if candidates.is_empty() {
        bail!(
            "no supported configuration files found in {}",
            selected.path.display()
        );
    }
    println!(
        "Found {} supported configuration file(s).",
        candidates.len()
    );
    let choices: Vec<_> = candidates
        .iter()
        .map(|path| path.display().to_string())
        .collect();
    let selected_files = select_many(
        "Select files to manage (TAB selects, ENTER confirms)",
        &choices,
    )?;
    if selected_files.is_empty() {
        println!("No configuration files selected.");
        return Ok(());
    }
    let selected_count = selected_files.len();
    let owner = selected.template_name().to_owned();
    for selected_file in selected_files {
        let destination = PathBuf::from(selected_file);
        validate_relative(&destination, "configuration file")?;
        ensure_supported_config_file(&destination)?;
        let managed = ManagedFile {
            project: owner.clone(),
            destination: destination.clone(),
        };
        if !config.managed_files.contains(&managed) {
            config.managed_files.push(managed);
        }
        create_empty_overlay(&paths.global_overlays_dir().join(&destination))?;
        create_empty_overlay(&paths.overlays_dir(&owner).join(&destination))?;
    }
    config.managed_files.sort_by(|left, right| {
        left.project
            .cmp(&right.project)
            .then_with(|| left.destination.cmp(&right.destination))
    });
    save_config(paths, &config)?;
    println!(
        "Configured {} overlay mapping(s)\n  Owner: {}\n  Directory: {}",
        selected_count,
        owner,
        paths.overlays_dir(&owner).display()
    );
    launch_after_mutation(
        &config.launchers.config_editor,
        &paths.overlays_dir(&owner),
        "configuration editor",
    );
    Ok(())
}

fn config_global_add(paths: &Paths) -> Result<()> {
    let config = load_config(paths)?;
    let filename: String = Input::new()
        .with_prompt("Global overlay path relative to the project root")
        .interact_text()?;
    let filename = PathBuf::from(filename.trim());
    validate_relative(&filename, "global overlay path")?;
    ensure_supported_config_file(&filename)?;
    let overlay = paths.global_overlays_dir().join(&filename);
    create_empty_overlay(&overlay)?;
    println!("Created global overlay\n  {}", overlay.display());
    launch_after_mutation(
        &config.launchers.config_editor,
        &paths.global_overlays_dir(),
        "configuration editor",
    );
    Ok(())
}

fn create_empty_overlay(path: &Path) -> Result<()> {
    if path.exists() {
        return Ok(());
    }
    fs::create_dir_all(path.parent().context("overlay path has no parent")?)?;
    fs::write(path, "")?;
    Ok(())
}

fn discover_config_files(project: &Path) -> Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    collect_config_files(project, project, &mut files)?;
    files.sort();
    Ok(files)
}

fn discover_copy_files(global: &Path) -> Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    if global.is_dir() {
        collect_copy_files(global, global, &mut files)?;
    }
    files.retain(|path| !is_under_src(path));
    files.sort();
    Ok(files)
}

fn collect_copy_files(root: &Path, current: &Path, files: &mut Vec<PathBuf>) -> Result<()> {
    for entry in fs::read_dir(current)? {
        let path = entry?.path();
        if path.is_dir() {
            collect_copy_files(root, &path, files)?;
        } else if path.is_file() {
            files.push(path.strip_prefix(root)?.to_owned());
        }
    }
    Ok(())
}

fn is_under_src(path: &Path) -> bool {
    path.starts_with(Path::new("src"))
}

fn collect_config_files(root: &Path, current: &Path, files: &mut Vec<PathBuf>) -> Result<()> {
    for entry in fs::read_dir(current)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            if path.file_name().is_some_and(is_ignored_config_directory) {
                continue;
            }
            collect_config_files(root, &path, files)?;
        } else if is_supported_config_file(&path) {
            files.push(path.strip_prefix(root)?.to_owned());
        }
    }
    Ok(())
}

fn is_ignored_config_directory(name: &std::ffi::OsStr) -> bool {
    matches!(
        name.to_str(),
        Some(".git" | ".worktrees" | ".idea" | "target" | "build" | "node_modules")
    )
}

fn ensure_supported_config_file(path: &Path) -> Result<()> {
    if is_supported_config_file(path) {
        Ok(())
    } else {
        bail!(
            "{} must end in .yml, .yaml, .properties, or .env",
            path.display()
        )
    }
}

fn is_supported_config_file(path: &Path) -> bool {
    if path.file_name().is_some_and(|name| name == ".env") {
        return true;
    }
    matches!(
        path.extension().and_then(|extension| extension.to_str()),
        Some("yml" | "yaml" | "properties" | "env")
    )
}

fn merge_config_file(
    destination: &Path,
    base: &str,
    global: &Path,
    project: &Path,
) -> Result<String> {
    match destination
        .extension()
        .and_then(|extension| extension.to_str())
    {
        Some("yml" | "yaml") => merge_yaml(base, global, project),
        Some("properties") => merge_key_values(base, global, project, KeyValueFormat::Properties),
        Some("env") | None if destination.file_name().is_some_and(|name| name == ".env") => {
            merge_key_values(base, global, project, KeyValueFormat::Env)
        }
        _ => bail!(
            "unsupported configuration file type: {}",
            destination.display()
        ),
    }
}

fn read_optional_overlay(path: &Path) -> Result<Option<String>> {
    if !path.exists() {
        return Ok(None);
    }
    let content = fs::read_to_string(path)
        .with_context(|| format!("cannot read overlay {}", path.display()))?;
    Ok((!content.trim().is_empty()).then_some(content))
}

fn merge_yaml(base: &str, global_path: &Path, project_path: &Path) -> Result<String> {
    let overlays = [
        read_optional_overlay(global_path)?,
        read_optional_overlay(project_path)?,
    ];
    if overlays.iter().all(Option::is_none) {
        return Ok(base.to_owned());
    }
    let mut merged = parse_yaml_mapping(base, "base configuration")?;
    for (path, overlay) in [global_path, project_path].into_iter().zip(overlays) {
        let Some(overlay) = overlay else {
            continue;
        };
        let overlay = parse_yaml_mapping(&overlay, &format!("overlay {}", path.display()))?;
        validate_yaml_overlay(&merged, &overlay)?;
        merge_yaml_value(&mut merged, overlay, "")?;
    }
    serde_yaml::to_string(&merged).context("cannot render merged YAML")
}

fn parse_yaml_mapping(content: &str, label: &str) -> Result<Value> {
    reject_duplicate_yaml_keys(content, label)?;
    let value: Value =
        serde_yaml::from_str(content).with_context(|| format!("invalid YAML in {label}"))?;
    if !matches!(value, Value::Mapping(_)) {
        bail!("{label} must contain a YAML mapping at its root");
    }
    Ok(value)
}

fn reject_duplicate_yaml_keys(content: &str, label: &str) -> Result<()> {
    let mut mappings: Vec<(usize, HashSet<String>)> = Vec::new();
    for line in content.lines() {
        let indentation = line.len() - line.trim_start().len();
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if trimmed.starts_with('-') {
            mappings.retain(|(indent, _)| *indent < indentation);
            continue;
        }
        let Some((key, _)) = trimmed.split_once(':') else {
            continue;
        };
        let key = key.trim();
        if key.is_empty() || key.contains(' ') || key.starts_with(['\'', '"']) {
            continue;
        }
        mappings.retain(|(indent, _)| *indent <= indentation);
        if mappings
            .last()
            .is_none_or(|(indent, _)| *indent != indentation)
        {
            mappings.push((indentation, HashSet::new()));
        }
        if !mappings
            .last_mut()
            .expect("mapping stack is populated")
            .1
            .insert(key.to_owned())
        {
            bail!("duplicate YAML key '{key}' in {label}");
        }
    }
    Ok(())
}

fn validate_yaml_overlay(base: &Value, overlay: &Value) -> Result<()> {
    let mut overlay_paths = BTreeSet::new();
    collect_overlay_paths(overlay, &mut Vec::new(), &mut overlay_paths)?;
    let mut base_dotted_paths = BTreeSet::new();
    collect_base_dotted_paths(base, &mut Vec::new(), &mut base_dotted_paths)?;
    for overlay_path in &overlay_paths {
        for base_path in &base_dotted_paths {
            if paths_overlap(overlay_path, base_path) {
                bail!(
                    "YAML overlay path '{}' conflicts with dotted base key '{}'; use a non-overlapping configuration structure",
                    overlay_path.join("."),
                    base_path.join(".")
                );
            }
        }
    }
    Ok(())
}

fn collect_overlay_paths(
    value: &Value,
    prefix: &mut Vec<String>,
    paths: &mut BTreeSet<Vec<String>>,
) -> Result<()> {
    let Value::Mapping(mapping) = value else {
        return Ok(());
    };
    for (key, value) in mapping {
        let Value::String(key) = key else {
            bail!("YAML overlay keys must be strings");
        };
        if key.contains('.') {
            bail!("YAML overlay key '{key}' is dotted; use nested mappings instead");
        }
        prefix.push(key.clone());
        paths.insert(prefix.clone());
        collect_overlay_paths(value, prefix, paths)?;
        prefix.pop();
    }
    Ok(())
}

fn collect_base_dotted_paths(
    value: &Value,
    prefix: &mut Vec<String>,
    paths: &mut BTreeSet<Vec<String>>,
) -> Result<()> {
    let Value::Mapping(mapping) = value else {
        return Ok(());
    };
    for (key, value) in mapping {
        let Value::String(key) = key else {
            continue;
        };
        let parts: Vec<_> = key.split('.').map(str::to_owned).collect();
        let dotted = parts.len() > 1;
        prefix.extend(parts);
        if dotted {
            paths.insert(prefix.clone());
        }
        collect_base_dotted_paths(value, prefix, paths)?;
        for _ in 0..key.split('.').count() {
            prefix.pop();
        }
    }
    Ok(())
}

fn paths_overlap(left: &[String], right: &[String]) -> bool {
    left.starts_with(right) || right.starts_with(left)
}

fn merge_yaml_value(base: &mut Value, overlay: Value, path: &str) -> Result<()> {
    match (base, overlay) {
        (Value::Mapping(base), Value::Mapping(overlay)) => merge_yaml_mapping(base, overlay, path),
        (base, overlay) if yaml_kind(base) == yaml_kind(&overlay) => {
            *base = overlay;
            Ok(())
        }
        (base, overlay) => bail!(
            "YAML type conflict at {}: base is {}, overlay is {}",
            if path.is_empty() { "root" } else { path },
            yaml_kind(base),
            yaml_kind(&overlay)
        ),
    }
}

fn merge_yaml_mapping(base: &mut Mapping, overlay: Mapping, path: &str) -> Result<()> {
    for (key, overlay_value) in overlay {
        let Value::String(key_name) = &key else {
            bail!("YAML overlay keys must be strings");
        };
        let child_path = if path.is_empty() {
            key_name.clone()
        } else {
            format!("{path}.{key_name}")
        };
        match base.get_mut(&key) {
            Some(base_value) => merge_yaml_value(base_value, overlay_value, &child_path)?,
            None => {
                base.insert(key, overlay_value);
            }
        }
    }
    Ok(())
}

fn yaml_kind(value: &Value) -> &'static str {
    match value {
        Value::Mapping(_) => "mapping",
        Value::Sequence(_) => "list",
        _ => "scalar",
    }
}

#[derive(Clone, Copy)]
enum KeyValueFormat {
    Properties,
    Env,
}

fn merge_key_values(
    base: &str,
    global_path: &Path,
    project_path: &Path,
    format: KeyValueFormat,
) -> Result<String> {
    let overlays = [
        read_optional_overlay(global_path)?,
        read_optional_overlay(project_path)?,
    ];
    if overlays.iter().all(Option::is_none) {
        return Ok(base.to_owned());
    }
    let mut document = KeyValueDocument::parse(base, format, "base configuration")?;
    for (path, overlay) in [global_path, project_path].into_iter().zip(overlays) {
        let Some(overlay) = overlay else {
            continue;
        };
        let overlay =
            KeyValueDocument::parse(&overlay, format, &format!("overlay {}", path.display()))?;
        document.apply(overlay);
    }
    Ok(document.render())
}

#[derive(Debug)]
struct KeyValueDocument {
    lines: Vec<String>,
    keys: HashMap<String, usize>,
    key_ranges: HashMap<String, (usize, usize)>,
    values: HashMap<String, String>,
    key_order: Vec<String>,
    trailing_newline: bool,
}

impl KeyValueDocument {
    fn parse(content: &str, format: KeyValueFormat, label: &str) -> Result<Self> {
        let mut document = Self {
            lines: content.lines().map(str::to_owned).collect(),
            keys: HashMap::new(),
            key_ranges: HashMap::new(),
            values: HashMap::new(),
            key_order: Vec::new(),
            trailing_newline: content.ends_with('\n'),
        };
        let mut index = 0;
        while index < document.lines.len() {
            let start = index;
            let mut logical = document.lines[index].clone();
            while matches!(format, KeyValueFormat::Properties)
                && logical.trim_end().ends_with('\\')
                && index + 1 < document.lines.len()
            {
                logical = logical
                    .trim_end()
                    .strip_suffix('\\')
                    .expect("continuation marker is present")
                    .to_owned();
                index += 1;
                logical.push_str(document.lines[index].trim_start());
            }
            if let Some((key, value)) = parse_key_value(&logical, format, label)? {
                if document.keys.contains_key(&key) {
                    bail!("duplicate key '{key}' in {label}");
                }
                document.keys.insert(key.clone(), start);
                document.key_ranges.insert(key.clone(), (start, index));
                document.key_order.push(key.clone());
                document.values.insert(key, value);
            }
            index += 1;
        }
        Ok(document)
    }

    fn apply(&mut self, overlay: Self) {
        for key in overlay.key_order {
            let value = overlay.values[&key].clone();
            if let Some((start, end)) = self.key_ranges.get(&key).copied() {
                self.lines.splice(start..=end, [format!("{key}={value}")]);
                let removed = end - start;
                for index in self.keys.values_mut() {
                    if *index > end {
                        *index -= removed;
                    }
                }
                for (range_start, range_end) in self.key_ranges.values_mut() {
                    if *range_start > end {
                        *range_start -= removed;
                        *range_end -= removed;
                    }
                }
                self.key_ranges.insert(key.clone(), (start, start));
            } else {
                self.keys.insert(key.clone(), self.lines.len());
                self.key_ranges
                    .insert(key.clone(), (self.lines.len(), self.lines.len()));
                self.lines.push(format!("{key}={value}"));
            }
        }
    }

    fn render(self) -> String {
        let mut rendered = self.lines.join("\n");
        if self.trailing_newline {
            rendered.push('\n');
        }
        rendered
    }
}

fn parse_key_value(
    line: &str,
    format: KeyValueFormat,
    label: &str,
) -> Result<Option<(String, String)>> {
    let trimmed = line.trim();
    if trimmed.is_empty()
        || trimmed.starts_with('#')
        || matches!(format, KeyValueFormat::Properties) && trimmed.starts_with('!')
    {
        return Ok(None);
    }
    let separator = match format {
        KeyValueFormat::Properties => line.find(['=', ':']),
        KeyValueFormat::Env => line.find('='),
    }
    .with_context(|| format!("invalid key/value entry '{line}' in {label}"))?;
    let key = line[..separator].trim();
    if key.is_empty() {
        bail!("empty key in {label}");
    }
    Ok(Some((
        key.to_owned(),
        line[separator + 1..].trim().to_owned(),
    )))
}

impl Project {
    fn template_name(&self) -> &str {
        self.template_project.as_deref().unwrap_or(&self.name)
    }
}

fn require_fzf() -> Result<()> {
    if Command::new("fzf").arg("--version").output().is_ok() {
        return Ok(());
    }
    bail!("'devx pick' requires fzf; install it with 'brew install fzf'")
}

fn select_project_cached(
    title: &str,
    projects: &[&Project],
    metadata: &HashMap<PathBuf, ProjectMetadata>,
) -> Result<Option<String>> {
    let wide = terminal_columns() >= 100;
    let header = if wide {
        "NAME\tBRANCH\tSTATE\tTYPE\tPATH"
    } else {
        "NAME\tBRANCH\tSTATE\tTYPE"
    };
    let choices: Vec<_> = projects
        .iter()
        .map(|project| project_picker_entry_cached(project, wide, metadata))
        .collect();
    select_table(title, header, &choices)
}

fn project_picker_entry_cached(
    project: &&Project,
    wide: bool,
    metadata: &HashMap<PathBuf, ProjectMetadata>,
) -> String {
    let branch = project.branch.as_deref().unwrap_or("detached");
    let state = metadata
        .get(&project.path)
        .map(|entry| {
            if unix_timestamp()
                .unwrap_or_default()
                .saturating_sub(entry.status_checked_at)
                > 300
            {
                match entry.status.as_str() {
                    "clean" => "clean*",
                    "dirty" => "dirty*",
                    status => status,
                }
            } else {
                entry.status.as_str()
            }
        })
        .unwrap_or("stale");
    let kind = if project.is_worktree {
        "worktree"
    } else {
        "repo"
    };
    let row = format!(
        "{}\t{}\t{}\t{}\t{}",
        project.name,
        branch,
        state,
        kind,
        display_path(&project.path)
    );
    if wide {
        format!("{}\t{row}", project.name)
    } else {
        format!(
            "{}\t{}\t{}\t{}\t{}",
            project.name, project.name, branch, state, kind
        )
    }
}

fn display_path(path: &Path) -> String {
    env::var_os("HOME")
        .map(PathBuf::from)
        .and_then(|home| {
            path.strip_prefix(home)
                .ok()
                .map(|path| format!("~/{}", path.display()))
        })
        .unwrap_or_else(|| path.display().to_string())
}

fn record_open(config: &mut Config, name: &str, paths: &Paths) -> Result<()> {
    let usage = config.usage.entry(name.to_owned()).or_default();
    usage.opens += 1;
    usage.last_opened = unix_timestamp()?;
    save_config(paths, config)
}

fn unix_timestamp() -> Result<u64> {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .context("system clock is before Unix epoch")
        .map(|duration| duration.as_secs())
}

fn is_dirty(path: &Path) -> bool {
    git_output(path, ["status", "--porcelain"])
        .map(|output| !output.is_empty())
        .unwrap_or(true)
}

fn select_fzf(prompt: &str, choices: &[String], args: &[String]) -> Result<Option<String>> {
    let mut child = Command::new("fzf")
        .args(["--prompt", &format!("{prompt}> ")])
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .context("could not start fzf")?;
    let input = choices.join("\n");
    child
        .stdin
        .as_mut()
        .context("could not open fzf input")?
        .write_all(input.as_bytes())?;
    let output = child.wait_with_output()?;
    if output.status.code() == Some(130) || output.status.code() == Some(1) {
        return Ok(None);
    }
    if !output.status.success() {
        bail!("fzf failed with status {}", output.status);
    }
    let selection = String::from_utf8(output.stdout).context("fzf returned non-UTF-8 output")?;
    Ok(Some(selection.trim_end().to_owned()))
}

fn select_one(prompt: &str, choices: &[String]) -> Result<Option<String>> {
    select_fzf(
        prompt,
        choices,
        &["--height".into(), "~40%".into(), "--ignore-case".into()],
    )
}

fn select_table(prompt: &str, header: &str, rows: &[String]) -> Result<Option<String>> {
    if rows.is_empty() {
        return Ok(None);
    }
    let selection = select_fzf(
        prompt,
        rows,
        &[
            "--height".into(),
            "~70%".into(),
            "--ignore-case".into(),
            "--delimiter".into(),
            "\t".into(),
            "--with-nth".into(),
            "2..".into(),
            "--header".into(),
            header.into(),
            "--tabstop".into(),
            "2".into(),
        ],
    )?;
    let Some(selection) = selection else {
        return Ok(None);
    };
    Ok(selection
        .split_once('\t')
        .map(|(identifier, _)| identifier.to_owned()))
}

fn terminal_columns() -> u16 {
    Command::new("tput")
        .arg("cols")
        .output()
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .and_then(|columns| columns.trim().parse().ok())
        .unwrap_or(80)
}

fn select_many(prompt: &str, choices: &[String]) -> Result<Vec<String>> {
    if choices.is_empty() {
        return Ok(Vec::new());
    }
    Ok(select_fzf(
        prompt,
        choices,
        &[
            "--height".into(),
            "~70%".into(),
            "--multi".into(),
            "--ignore-case".into(),
        ],
    )?
    .map(|selection| selection.lines().map(str::to_owned).collect())
    .unwrap_or_default())
}

fn launch(template: &[String], path: &Path, kind: &str) -> Result<()> {
    launch_command(template, &path.to_string_lossy(), kind)
}

fn launch_command(template: &[String], command: &str, kind: &str) -> Result<()> {
    let (program, arguments) = template
        .split_first()
        .with_context(|| format!("{kind} launcher is empty"))?;
    let arguments: Vec<_> = arguments
        .iter()
        .map(|argument| {
            argument
                .replace("{path}", command)
                .replace("{command}", command)
        })
        .collect();
    Command::new(program)
        .args(arguments)
        .spawn()
        .with_context(|| format!("cannot launch configured {kind} command"))?;
    Ok(())
}

fn fetch_default_branch(repository: &Path) -> Result<String> {
    run_git(repository, ["fetch", "origin"])?;
    let output = Command::new("git")
        .args(["ls-remote", "--symref", "origin", "HEAD"])
        .current_dir(repository)
        .output()
        .context("could not query origin's default branch")?;
    if !output.status.success() {
        bail!(
            "could not determine origin's default branch in {}: {}",
            repository.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let output = String::from_utf8(output.stdout).context("git returned non-UTF-8 output")?;
    let reference = output
        .lines()
        .find_map(|line| line.strip_prefix("ref: "))
        .and_then(|line| line.split_once('\t'))
        .map(|(reference, _)| reference)
        .and_then(|reference| reference.strip_prefix("refs/heads/"));
    let branch = reference.context("origin has no default branch")?;
    let remote_branch = format!("refs/remotes/origin/{branch}");
    run_git(
        repository,
        ["rev-parse", "--verify", "--quiet", &remote_branch],
    )?;
    Ok(branch.to_owned())
}

fn update_primary_default_branch(repository: &Path, default_branch: &str) -> Result<()> {
    let branch = git_branch(repository).context(
        "the primary checkout is detached; check out origin's default branch before creating a worktree",
    )?;
    if branch != default_branch {
        bail!(
            "the primary checkout is on '{branch}', not origin's default branch '{default_branch}'; check out '{default_branch}' before creating a worktree"
        );
    }
    if is_dirty(repository) {
        eprintln!(
            "warning: the primary checkout has uncommitted changes; leaving it untouched and creating the worktree from origin/{default_branch}"
        );
        return Ok(());
    }
    let remote_branch = format!("origin/{default_branch}");
    run_git(repository, ["merge", "--ff-only", &remote_branch])
        .context("could not fast-forward the primary checkout before creating the worktree")
}

fn validate_branch(repository: &Path, branch: &str) -> Result<()> {
    run_git(repository, ["check-ref-format", "--branch", branch])
}

fn default_worktree_name(project: &str, branch: &str) -> String {
    format!("{project}-{}", branch.replace('/', "-"))
}

fn worktree_directory_name(branch: &str) -> String {
    branch.replace('/', "-")
}

fn run_git<const N: usize>(repository: &Path, arguments: [&str; N]) -> Result<()> {
    run_git_vec(repository, &arguments)
}

fn run_git_vec(repository: &Path, arguments: &[&str]) -> Result<()> {
    let output = Command::new("git")
        .args(arguments)
        .current_dir(repository)
        .output()
        .context("could not start git")?;
    if output.status.success() {
        return Ok(());
    }
    bail!(
        "git failed in {}: {}",
        repository.display(),
        String::from_utf8_lossy(&output.stderr).trim()
    );
}

fn git_output<const N: usize>(repository: &Path, arguments: [&str; N]) -> Result<String> {
    let output = Command::new("git")
        .args(arguments)
        .current_dir(repository)
        .output()
        .context("could not start git")?;
    if !output.status.success() {
        bail!(
            "git failed in {}: {}",
            repository.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    String::from_utf8(output.stdout)
        .context("git returned non-UTF-8 output")
        .map(|output| output.trim().to_owned())
}

fn get_project<'a>(projects: &'a [Project], name: &str) -> Result<&'a Project> {
    projects
        .iter()
        .find(|project| project.name == name)
        .with_context(|| format!("no project named '{name}' is registered"))
}

fn validate_relative(path: &Path, label: &str) -> Result<()> {
    if path.is_absolute()
        || path
            .components()
            .any(|component| component == std::path::Component::ParentDir)
    {
        bail!("{label} must be a relative path without '..'");
    }
    Ok(())
}

fn load_config(paths: &Paths) -> Result<Config> {
    let file = paths.config_file();
    if !file.exists() {
        bail!("configuration not found; run 'devx init'");
    }
    let mut config: Config = toml::from_str(&fs::read_to_string(&file)?)
        .with_context(|| format!("invalid configuration in {}", file.display()))?;
    validate_profiles(&config.launchers)?;
    let cache = load_cache(paths)?;
    let registered_paths: HashSet<_> = config
        .projects
        .iter()
        .map(|project| project.path.clone())
        .collect();
    config.cached_projects = cache
        .projects
        .iter()
        .map(|entry| entry.project.clone())
        .filter(|project| !registered_paths.contains(&project.path))
        .collect();
    config.metadata = cache
        .projects
        .into_iter()
        .map(|entry| (entry.project.path.clone(), entry))
        .collect();
    let legacy_raycast_terminals: [Vec<String>; 2] = [
        vec![
            "open".into(),
            "-a".into(),
            "Ghostty".into(),
            "--args".into(),
            "-e".into(),
            "zsh".into(),
            "-lc".into(),
            "exec {command}".into(),
        ],
        vec![
            "open".into(),
            "-n".into(),
            "-a".into(),
            "Ghostty".into(),
            "--args".into(),
            "-e".into(),
            "zsh".into(),
            "-lc".into(),
            "{command}; status=$?; if (( status != 0 )); then print -u2 \"devx failed with status $status\"; read \"?Press Enter to close...\"; fi; exit $status".into(),
        ],
    ];
    let launcher_migrated = legacy_raycast_terminals.contains(&config.launchers.raycast_terminal);
    if launcher_migrated {
        config.launchers.raycast_terminal = default_raycast_terminal();
    }
    if cache.refreshed_at == 0 {
        refresh_project_cache(&mut config)?;
        save_cache(paths, &config)?;
    }
    if launcher_migrated {
        save_config(paths, &config)?;
    }
    Ok(config)
}

fn load_cache(paths: &Paths) -> Result<Cache> {
    let file = paths.cache_file();
    if !file.exists() {
        return Ok(Cache::default());
    }
    toml::from_str(&fs::read_to_string(&file)?)
        .with_context(|| format!("invalid cache in {}", file.display()))
}

fn save_cache(paths: &Paths, config: &Config) -> Result<()> {
    let projects = config
        .projects
        .iter()
        .chain(config.cached_projects.iter())
        .map(|project| {
            config
                .metadata
                .get(&project.path)
                .cloned()
                .unwrap_or_else(|| ProjectMetadata {
                    project: project.clone(),
                    status: "unknown".into(),
                    status_checked_at: 0,
                })
        })
        .collect();
    save_cache_file(
        paths,
        &Cache {
            projects,
            refreshed_at: unix_timestamp()?,
        },
    )
}

fn save_cache_file(paths: &Paths, cache: &Cache) -> Result<()> {
    fs::create_dir_all(&paths.config_dir)?;
    let destination = paths.cache_file();
    let temporary = paths.config_dir.join(format!(
        ".cache-{}-{}.tmp",
        std::process::id(),
        TEMPORARY_SEQUENCE.fetch_add(1, Ordering::Relaxed)
    ));
    fs::write(&temporary, toml::to_string_pretty(cache)?)?;
    fs::rename(&temporary, destination)?;
    Ok(())
}

struct ConfigLock {
    file: fs::File,
}

impl ConfigLock {
    fn acquire(paths: &Paths) -> Result<Self> {
        let path = paths.config_dir.with_extension("lock");
        fs::create_dir_all(path.parent().context("configuration lock has no parent")?)?;
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .context("cannot open devx configuration lock")?;
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match file.try_lock_exclusive() {
                Ok(()) => return Ok(Self { file }),
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    if Instant::now() >= deadline {
                        bail!(
                            "configuration is busy; try again after the other devx command completes"
                        );
                    }
                    thread::sleep(Duration::from_millis(50));
                }
                Err(error) => return Err(error).context("cannot lock devx configuration"),
            }
        }
    }
}

impl Drop for ConfigLock {
    fn drop(&mut self) {
        self.file.unlock().ok();
    }
}

fn save_config(paths: &Paths, config: &Config) -> Result<()> {
    fs::create_dir_all(&paths.config_dir)?;
    let destination = paths.config_file();
    let temporary = paths.config_dir.join(format!(
        ".config-{}-{}.tmp",
        std::process::id(),
        TEMPORARY_SEQUENCE.fetch_add(1, Ordering::Relaxed)
    ));
    let contents = toml::to_string_pretty(config)?;
    if let Err(error) = create_temporary_file(&temporary, contents.as_bytes()) {
        fs::remove_file(&temporary).ok();
        return Err(error)
            .with_context(|| format!("cannot stage configuration {}", destination.display()));
    }
    if let Ok(metadata) = fs::metadata(&destination)
        && let Err(error) = fs::set_permissions(&temporary, metadata.permissions())
    {
        fs::remove_file(&temporary).ok();
        return Err(error)
            .with_context(|| format!("cannot preserve permissions for {}", destination.display()));
    }
    fs::File::open(&temporary)?.sync_all()?;
    if let Err(error) = fs::rename(&temporary, &destination) {
        let cleanup = remove_file_report(&temporary);
        return Err(error).with_context(|| {
            format!(
                "cannot replace configuration {}; {cleanup}",
                destination.display()
            )
        });
    }
    sync_directory(&paths.config_dir).with_context(|| {
        format!(
            "configuration was replaced at {}, but directory durability could not be confirmed",
            destination.display()
        )
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn config_apply_accepts_noninteractive_confirmation() {
        let cli = Cli::try_parse_from(["devx", "config", "apply", "api", "--yes"]).unwrap();
        assert!(matches!(
            cli.command,
            Commands::Config(ConfigCommand::Apply { project, yes: true }) if project == "api"
        ));
    }

    #[test]
    fn picker_uses_only_configured_profiles() {
        let launchers = Launchers {
            picker_profiles: vec!["terminal".into(), "zed".into()],
            ..Launchers::default()
        };

        assert_eq!(
            profile_choices(&launchers, &launchers.picker_profiles).unwrap(),
            ["terminal\tTerminal", "zed\tZed"]
        );
        validate_picker_profiles(&launchers).unwrap();
    }

    #[test]
    fn picker_rejects_unknown_or_duplicate_profiles() {
        let launchers = Launchers {
            picker_profiles: vec!["terminal".into(), "terminal".into()],
            ..Launchers::default()
        };
        assert!(validate_picker_profiles(&launchers).is_err());

        let launchers = Launchers {
            picker_profiles: vec!["missing".into()],
            ..Launchers::default()
        };
        assert!(validate_picker_profiles(&launchers).is_err());
    }

    #[test]
    fn rejects_unsafe_relative_paths() {
        assert!(validate_relative(Path::new("bootstrap.yml"), "template").is_ok());
        assert!(validate_relative(Path::new("../bootstrap.yml"), "template").is_err());
        assert!(validate_relative(Path::new("/tmp/bootstrap.yml"), "template").is_err());
    }

    #[test]
    fn saves_and_loads_config() {
        let directory = tempdir().unwrap();
        let paths = Paths {
            config_dir: directory.path().join("devx"),
        };
        let config = Config {
            projects: vec![Project {
                name: "api".into(),
                path: PathBuf::from("/tmp/api"),
                template_project: None,
                branch: None,
                is_worktree: false,
            }],
            roots: Vec::new(),
            usage: HashMap::new(),
            launchers: Launchers::default(),
            workspace: Default::default(),
            managed_files: Vec::new(),
            cached_projects: Vec::new(),
            metadata: HashMap::new(),
        };
        save_config(&paths, &config).unwrap();
        let loaded = load_config(&paths).unwrap();
        assert_eq!(loaded.projects[0].name, "api");
        assert_eq!(loaded.projects[0].path, PathBuf::from("/tmp/api"));
    }

    #[test]
    fn config_save_replaces_atomically_and_preserves_permissions() {
        #[cfg(unix)]
        use std::os::unix::fs::PermissionsExt;

        let directory = tempdir().unwrap();
        let paths = Paths {
            config_dir: directory.path().join("devx"),
        };
        save_config(&paths, &Config::default()).unwrap();
        #[cfg(unix)]
        fs::set_permissions(paths.config_file(), fs::Permissions::from_mode(0o600)).unwrap();
        let config = Config {
            ..Config::default()
        };
        save_config(&paths, &config).unwrap();
        assert!(
            toml::from_str::<Config>(&fs::read_to_string(paths.config_file()).unwrap()).is_ok()
        );
        #[cfg(unix)]
        assert_eq!(
            fs::metadata(paths.config_file())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        assert!(fs::read_dir(paths.config_dir).unwrap().all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .contains(".tmp")
        }));
    }

    #[test]
    fn config_lock_reports_contention() {
        let directory = tempdir().unwrap();
        let paths = Paths {
            config_dir: directory.path().join("devx"),
        };
        let lock = ConfigLock::acquire(&paths).unwrap();
        assert!(ConfigLock::acquire(&paths).is_err());
        drop(lock);
        assert!(ConfigLock::acquire(&paths).is_ok());
    }

    #[test]
    fn config_lock_is_bounded_when_contended() {
        let directory = tempdir().unwrap();
        let paths = Paths {
            config_dir: directory.path().join("devx"),
        };
        let lock = ConfigLock::acquire(&paths).unwrap();
        let started = Instant::now();
        assert!(ConfigLock::acquire(&paths).is_err());
        assert!(started.elapsed() >= Duration::from_secs(5));
        drop(lock);
    }

    #[test]
    fn derives_repository_names_from_standard_clone_urls() {
        for (url, expected) in [
            ("https://example.test/group/api.git", "api"),
            ("https://example.test/group/api", "api"),
            ("git@example.test:group/api.git", "api"),
            ("git@example.test:group/api", "api"),
            ("ssh://git@example.test/group/api.git/", "api"),
        ] {
            assert_eq!(repository_name_from_url(url).unwrap(), expected);
        }
        for url in ["", "/", ".", ".."] {
            assert!(repository_name_from_url(url).is_err());
        }
    }

    #[cfg(unix)]
    #[test]
    fn batch_write_preserves_permissions_and_leaves_no_temp_files() {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempdir().unwrap();
        let destination = directory.path().join("config.properties");
        fs::write(&destination, "value=old\n").unwrap();
        fs::set_permissions(&destination, fs::Permissions::from_mode(0o640)).unwrap();
        write_config_batch(
            &fs::canonicalize(directory.path()).unwrap(),
            directory.path(),
            vec![OverlayChange {
                identity: file_identity(&destination).unwrap(),
                destination: destination.clone(),
                old: "value=old\n".into(),
                new: "value=new\n".into(),
                diff: String::new(),
            }],
        )
        .unwrap();
        assert_eq!(fs::read_to_string(&destination).unwrap(), "value=new\n");
        assert_eq!(
            fs::metadata(&destination).unwrap().permissions().mode() & 0o777,
            0o640
        );
        assert!(fs::read_dir(directory.path()).unwrap().all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".devx-")
        }));
    }

    #[test]
    fn batch_write_rejects_content_changed_after_preview() {
        let directory = tempdir().unwrap();
        let destination = directory.path().join("config.properties");
        fs::write(&destination, "value=previewed\n").unwrap();
        let change = OverlayChange {
            identity: file_identity(&destination).unwrap(),
            destination: destination.clone(),
            old: "value=previewed\n".into(),
            new: "value=overlay\n".into(),
            diff: String::new(),
        };
        fs::write(&destination, "value=concurrent\n").unwrap();

        let error = write_config_batch(
            &fs::canonicalize(directory.path()).unwrap(),
            directory.path(),
            vec![change],
        )
        .unwrap_err();

        assert!(error.to_string().contains("content changed after preview"));
        assert_eq!(
            fs::read_to_string(destination).unwrap(),
            "value=concurrent\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn batch_write_rejects_parent_replaced_with_symlink() {
        use std::os::unix::fs::symlink;

        let directory = tempdir().unwrap();
        let checkout = directory.path().join("checkout");
        let parent = checkout.join("config");
        let outside = directory.path().join("outside");
        fs::create_dir_all(&parent).unwrap();
        fs::create_dir_all(&outside).unwrap();
        let destination = parent.join("app.yml");
        fs::write(&destination, "value: previewed\n").unwrap();
        let change = OverlayChange {
            identity: file_identity(&destination).unwrap(),
            destination: destination.clone(),
            old: "value: previewed\n".into(),
            new: "value: overlay\n".into(),
            diff: String::new(),
        };
        fs::remove_dir_all(&parent).unwrap();
        fs::write(outside.join("app.yml"), "value: outside\n").unwrap();
        symlink(&outside, &parent).unwrap();

        let error = write_config_batch(
            &fs::canonicalize(&checkout).unwrap(),
            &checkout,
            vec![change],
        )
        .unwrap_err();

        assert!(
            error
                .to_string()
                .contains("symlinked managed configuration")
        );
        assert_eq!(
            fs::read_to_string(outside.join("app.yml")).unwrap(),
            "value: outside\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn raycast_path_validation_rejects_parent_and_broken_final_symlinks() {
        use std::os::unix::fs::symlink;

        let directory = tempdir().unwrap();
        let root = directory.path().join("Script Commands");
        let outside = directory.path().join("outside");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&outside).unwrap();
        symlink(&outside, root.join("devx")).unwrap();
        let script = root.join("devx/devx-pick.sh");
        assert!(validate_path_components(&root, &script, true, "Raycast script").is_err());

        fs::remove_file(root.join("devx")).unwrap();
        fs::create_dir(root.join("devx")).unwrap();
        symlink(directory.path().join("missing"), &script).unwrap();
        assert!(validate_path_components(&root, &script, true, "Raycast script").is_err());
        assert!(validate_path_components(&root, &script, false, "Raycast script").is_err());
    }

    #[test]
    fn file_snapshot_rejects_changed_or_unexpected_raycast_script() {
        let directory = tempdir().unwrap();
        let script = directory.path().join("devx-pick.sh");
        fs::write(&script, "previewed").unwrap();
        let snapshot = file_snapshot(&script, "Raycast script").unwrap();

        fs::write(&script, "changed").unwrap();
        assert!(
            validate_file_snapshot(&script, Some(&snapshot), "Raycast script")
                .unwrap_err()
                .to_string()
                .contains("changed after confirmation")
        );
        assert!(
            validate_file_snapshot(&script, None, "Raycast script")
                .unwrap_err()
                .to_string()
                .contains("appeared after confirmation")
        );
    }

    #[test]
    fn rolls_back_created_git_worktree_and_branch() {
        let directory = tempdir().unwrap();
        let repository = directory.path().join("repository");
        let worktree = directory.path().join("worktree");
        fs::create_dir(&repository).unwrap();
        run_git(&repository, ["init"]).unwrap();
        run_git(&repository, ["config", "user.email", "devx@example.test"]).unwrap();
        run_git(&repository, ["config", "user.name", "devx test"]).unwrap();
        fs::write(repository.join("README"), "test\n").unwrap();
        run_git(&repository, ["add", "README"]).unwrap();
        run_git(&repository, ["commit", "-m", "initial"]).unwrap();
        run_git(
            &repository,
            [
                "worktree",
                "add",
                "-b",
                "feature",
                worktree.to_str().unwrap(),
            ],
        )
        .unwrap();

        assert!(rollback_created_worktree(&repository, &worktree, "feature", true).is_empty());
        assert!(!worktree.exists());
        assert!(
            !Command::new("git")
                .args(["show-ref", "--verify", "refs/heads/feature"])
                .current_dir(&repository)
                .status()
                .unwrap()
                .success()
        );
    }

    #[test]
    fn fetches_remote_default_branch_without_local_origin_head() {
        let directory = tempdir().unwrap();
        let source = directory.path().join("source");
        let remote = directory.path().join("remote.git");
        let clone = directory.path().join("clone");
        fs::create_dir(&source).unwrap();
        run_git(&source, ["init", "--initial-branch", "main"]).unwrap();
        run_git(&source, ["config", "user.email", "devx@example.test"]).unwrap();
        run_git(&source, ["config", "user.name", "devx test"]).unwrap();
        fs::write(source.join("README"), "test\n").unwrap();
        run_git(&source, ["add", "README"]).unwrap();
        run_git(&source, ["commit", "-m", "initial"]).unwrap();
        run_git(
            &source,
            [
                "init",
                "--bare",
                "--initial-branch",
                "main",
                remote.to_str().unwrap(),
            ],
        )
        .unwrap();
        run_git(
            &source,
            ["remote", "add", "origin", remote.to_str().unwrap()],
        )
        .unwrap();
        run_git(&source, ["push", "origin", "main"]).unwrap();
        run_git(
            &source,
            ["clone", remote.to_str().unwrap(), clone.to_str().unwrap()],
        )
        .unwrap();
        run_git(&clone, ["remote", "set-head", "origin", "--delete"]).unwrap();

        assert_eq!(fetch_default_branch(&clone).unwrap(), "main");
        update_primary_default_branch(&clone, "main").unwrap();
        assert_eq!(git_branch(&clone).as_deref(), Some("main"));
        assert_eq!(
            git_output(&clone, ["rev-parse", "HEAD"]).unwrap(),
            git_output(&clone, ["rev-parse", "origin/main"]).unwrap()
        );
    }

    #[test]
    fn creates_worktree_when_primary_checkout_is_dirty() {
        let directory = tempdir().unwrap();
        let source = directory.path().join("source");
        let remote = directory.path().join("remote.git");
        let clone = directory.path().join("clone");
        let worktree = directory.path().join("worktree");
        fs::create_dir(&source).unwrap();
        run_git(&source, ["init", "--initial-branch", "main"]).unwrap();
        run_git(&source, ["config", "user.email", "devx@example.test"]).unwrap();
        run_git(&source, ["config", "user.name", "devx test"]).unwrap();
        fs::write(source.join("README"), "test\n").unwrap();
        run_git(&source, ["add", "README"]).unwrap();
        run_git(&source, ["commit", "-m", "initial"]).unwrap();
        run_git(
            &source,
            [
                "init",
                "--bare",
                "--initial-branch",
                "main",
                remote.to_str().unwrap(),
            ],
        )
        .unwrap();
        run_git(
            &source,
            ["remote", "add", "origin", remote.to_str().unwrap()],
        )
        .unwrap();
        run_git(&source, ["push", "origin", "main"]).unwrap();
        run_git(
            &source,
            ["clone", remote.to_str().unwrap(), clone.to_str().unwrap()],
        )
        .unwrap();

        fs::write(clone.join("local-notes"), "keep me\n").unwrap();
        update_primary_default_branch(&clone, "main").unwrap();

        assert!(clone.join("local-notes").exists());
        run_git(
            &clone,
            [
                "worktree",
                "add",
                "--no-track",
                "-b",
                "feature",
                worktree.to_str().unwrap(),
                "origin/main",
            ],
        )
        .unwrap();
        assert_eq!(
            fs::read_to_string(worktree.join("README")).unwrap(),
            "test\n"
        );
    }

    #[test]
    fn worktree_name_replaces_branch_separators() {
        assert_eq!(
            default_worktree_name("api", "feature/login"),
            "api-feature-login"
        );
        assert_eq!(worktree_directory_name("feature/login"), "feature-login");
    }

    #[test]
    fn prefixes_every_discovered_name_in_a_collision() {
        let directory = tempdir().unwrap();
        let dev = directory.path().join("dev");
        let learning = directory.path().join("learning");
        fs::create_dir_all(dev.join("payments/.git")).unwrap();
        fs::create_dir_all(learning.join("payments/.git")).unwrap();
        let projects = discover_projects(&[
            ScanRoot {
                name: "dev".into(),
                path: dev,
            },
            ScanRoot {
                name: "learning".into(),
                path: learning,
            },
        ])
        .unwrap();
        let names: Vec<_> = projects.into_iter().map(|project| project.name).collect();
        assert_eq!(names, ["dev-payments", "learning-payments"]);
    }

    #[test]
    fn skips_stale_worktree_checkouts_during_discovery() {
        let directory = tempdir().unwrap();
        let root = directory.path().join("dev");
        let stale = root.join(".worktrees").join("api").join("Test-branch");
        fs::create_dir_all(&stale).unwrap();
        fs::write(
            stale.join(".git"),
            "gitdir: /missing/repository/.git/worktrees/Test-branch\n",
        )
        .unwrap();

        let projects = discover_projects(&[ScanRoot {
            name: "dev".into(),
            path: root,
        }])
        .unwrap();

        assert_eq!(
            projects
                .iter()
                .map(|project| project.path.clone())
                .collect::<Vec<_>>(),
            Vec::<PathBuf>::new()
        );
    }

    #[test]
    fn refresh_prunes_stale_registered_worktrees_but_keeps_repositories() {
        let directory = tempdir().unwrap();
        let root = directory.path().join("dev");
        let repository = root.join("api");
        fs::create_dir_all(&repository).unwrap();
        run_git(&repository, ["init", "--initial-branch", "main"]).unwrap();
        fs::write(repository.join("README"), "test\n").unwrap();
        run_git(&repository, ["add", "README"]).unwrap();
        run_git(
            &repository,
            [
                "-c",
                "user.email=devx@example.test",
                "-c",
                "user.name=devx test",
                "commit",
                "-m",
                "initial",
            ],
        )
        .unwrap();
        let root = fs::canonicalize(root).unwrap();
        let repository = fs::canonicalize(repository).unwrap();
        let stale = root.join(".worktrees/api/old");

        let mut config = Config {
            roots: vec![ScanRoot {
                name: "dev".into(),
                path: root,
            }],
            projects: vec![
                Project {
                    name: "api".into(),
                    path: repository.clone(),
                    template_project: None,
                    branch: Some("main".into()),
                    is_worktree: false,
                },
                Project {
                    name: "api-old".into(),
                    path: stale,
                    template_project: Some("api".into()),
                    branch: Some("old".into()),
                    is_worktree: true,
                },
            ],
            ..Config::default()
        };

        refresh_project_cache(&mut config).unwrap();

        assert_eq!(config.projects.len(), 1);
        assert_eq!(config.projects[0].name, "api");
        assert!(config.cached_projects.is_empty());
    }

    #[test]
    fn identifies_worktrees_by_primary_repository() {
        assert_eq!(
            project_context(Path::new("/dev/api/.worktrees/feature")),
            "api"
        );
    }

    #[test]
    fn merges_yaml_overlays_in_layer_order() {
        let directory = tempdir().unwrap();
        let global = directory.path().join("global.yml");
        let project = directory.path().join("project.yml");
        fs::write(
            &global,
            "spring:\n  config:\n    import: global\n  application:\n    name: global\n",
        )
        .unwrap();
        fs::write(&project, "spring:\n  application:\n    name: project\n").unwrap();

        let merged = merge_yaml(
            "spring:\n  application:\n    name: base\n  main:\n    banner-mode: off\n",
            &global,
            &project,
        )
        .unwrap();
        let value: Value = serde_yaml::from_str(&merged).unwrap();
        let expected: Value = serde_yaml::from_str(
            "spring:\n  application:\n    name: project\n  main:\n    banner-mode: off\n  config:\n    import: global\n",
        )
        .unwrap();
        assert_eq!(value, expected);
    }

    #[test]
    fn rejects_dotted_yaml_overlay_keys() {
        let directory = tempdir().unwrap();
        let global = directory.path().join("global.yml");
        fs::write(&global, "spring.application.name: local\n").unwrap();
        let error = merge_yaml(
            "spring: {}\n",
            &global,
            &directory.path().join("missing.yml"),
        )
        .unwrap_err();
        assert!(error.to_string().contains("dotted"));
    }

    #[test]
    fn rejects_duplicate_yaml_keys() {
        let error = parse_yaml_mapping("spring: one\nspring: two\n", "overlay").unwrap_err();
        assert!(error.to_string().contains("duplicate"));
    }

    #[test]
    fn rejects_yaml_type_conflicts() {
        let directory = tempdir().unwrap();
        let global = directory.path().join("global.yml");
        fs::write(&global, "spring: local\n").unwrap();
        let error = merge_yaml(
            "spring:\n  application: api\n",
            &global,
            &directory.path().join("missing.yml"),
        )
        .unwrap_err();
        assert!(error.to_string().contains("type conflict"));
    }

    #[test]
    fn merges_properties_without_rewriting_unmodified_lines() {
        let directory = tempdir().unwrap();
        let global = directory.path().join("global.properties");
        let project = directory.path().join("project.properties");
        fs::write(&global, "host=global\nnew=value\n").unwrap();
        fs::write(&project, "host=project\n").unwrap();
        let merged = merge_key_values(
            "# keep this comment\nhost=base\nport:8080\n",
            &global,
            &project,
            KeyValueFormat::Properties,
        )
        .unwrap();
        assert_eq!(
            merged,
            "# keep this comment\nhost=project\nport:8080\nnew=value\n"
        );
    }

    #[test]
    fn parses_properties_continuation_lines() {
        let directory = tempdir().unwrap();
        let global = directory.path().join("global.properties");
        fs::write(&global, "new=value\n").unwrap();

        let merged = merge_key_values(
            "spring.autoconfigure.exclude=\\\n  first,\\\n  second\n",
            &global,
            &directory.path().join("missing.properties"),
            KeyValueFormat::Properties,
        )
        .unwrap();

        assert_eq!(
            merged,
            "spring.autoconfigure.exclude=\\\n  first,\\\n  second\nnew=value\n"
        );
    }

    #[test]
    fn rejects_duplicate_key_value_entries() {
        let error = KeyValueDocument::parse("HOST=one\nHOST=two\n", KeyValueFormat::Env, "overlay")
            .unwrap_err();
        assert!(error.to_string().contains("duplicate key 'HOST'"));
    }

    #[test]
    fn creates_empty_overlay_under_requested_directory() {
        let directory = tempdir().unwrap();
        let overlay = directory
            .path()
            .join("configs/api/src/main/resources/bootstrap.yml");
        create_empty_overlay(&overlay).unwrap();
        assert_eq!(fs::read_to_string(overlay).unwrap(), "");
    }

    #[test]
    fn discovers_global_overlay_without_project_mapping() {
        let directory = tempdir().unwrap();
        let checkout = directory.path().join("api");
        let paths = Paths {
            config_dir: directory.path().join("devx"),
        };
        fs::create_dir_all(checkout.join("config")).unwrap();
        fs::write(checkout.join("config/app.yml"), "value: base\n").unwrap();
        fs::create_dir_all(paths.global_overlays_dir()).unwrap();
        fs::create_dir_all(paths.global_overlays_dir().join("config")).unwrap();
        fs::write(
            paths.global_overlays_dir().join("config/app.yml"),
            "value: global\n",
        )
        .unwrap();
        fs::write(
            paths
                .global_overlays_dir()
                .join("config/not-in-checkout.yml"),
            "value: unused\n",
        )
        .unwrap();

        let project = Project {
            name: "api".into(),
            path: checkout,
            template_project: None,
            branch: None,
            is_worktree: false,
        };
        let destinations =
            configured_overlay_destinations(&paths, &Config::default(), &project).unwrap();

        assert_eq!(destinations, vec![PathBuf::from("config/app.yml")]);
    }

    #[test]
    fn discovers_global_copy_files_only_outside_src() {
        let directory = tempdir().unwrap();
        let global = directory.path().join("global");
        fs::create_dir_all(global.join("src/main/resources")).unwrap();
        fs::write(global.join("gradle.properties"), "local=true\n").unwrap();
        fs::write(global.join("src/main/resources/app.yml"), "ignored\n").unwrap();
        fs::write(global.join("settings.properties"), "local=true\n").unwrap();

        assert_eq!(
            discover_copy_files(&global).unwrap(),
            vec![
                PathBuf::from("gradle.properties"),
                PathBuf::from("settings.properties")
            ]
        );
        assert!(is_under_src(Path::new("src/main/resources/app.yml")));
        assert!(!is_under_src(Path::new("src-backup/app.yml")));
    }

    #[test]
    fn uses_cached_projects_without_running_git() {
        let config = Config {
            cached_projects: vec![Project {
                name: "cached".into(),
                path: PathBuf::from("/not/a/repository"),
                template_project: None,
                branch: None,
                is_worktree: false,
            }],
            ..Config::default()
        };
        assert_eq!(available_projects(&config).unwrap()[0].name, "cached");
    }

    #[test]
    fn rejects_name_collisions_with_cached_projects() {
        let config = Config {
            cached_projects: vec![Project {
                name: "cached".into(),
                path: PathBuf::from("/tmp/cached"),
                template_project: None,
                branch: None,
                is_worktree: false,
            }],
            ..Config::default()
        };
        assert!(!project_name_available(&config, "cached").unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlinked_config_outside_checkout() {
        use std::os::unix::fs::symlink;

        let directory = tempdir().unwrap();
        let checkout = directory.path().join("checkout");
        let outside = directory.path().join("outside.yml");
        fs::create_dir_all(&checkout).unwrap();
        fs::write(&outside, "key: value\n").unwrap();
        symlink(&outside, checkout.join("config.yml")).unwrap();
        let error = ensure_within_checkout(
            &fs::canonicalize(&checkout).unwrap(),
            &checkout.join("config.yml"),
            &checkout,
        )
        .unwrap_err();
        assert!(error.to_string().contains("symlink"));
    }

    #[test]
    fn collects_app_bundle_names() {
        let directory = tempdir().unwrap();
        fs::create_dir_all(directory.path().join("Zed.app")).unwrap();
        fs::create_dir_all(directory.path().join("Ghostty.app")).unwrap();
        fs::write(directory.path().join("notes.txt"), "not an app").unwrap();
        let mut applications = BTreeSet::new();
        collect_applications(directory.path(), &mut applications).unwrap();
        assert_eq!(
            applications.into_iter().collect::<Vec<_>>(),
            ["Ghostty", "Zed"]
        );
    }

    #[test]
    fn extracts_configured_application_name() {
        assert_eq!(launcher_application(&default_terminal()), Some("Ghostty"));
    }

    #[test]
    fn expands_tilde_scan_root_input() {
        let home = PathBuf::from(env::var_os("HOME").unwrap());
        assert_eq!(expand_home_path("~").unwrap(), home);
        assert_eq!(expand_home_path("~/dev").unwrap(), home.join("dev"));
    }

    #[test]
    fn uses_directory_name_when_scan_root_alias_is_empty() {
        let default_name = "dev".to_owned();
        let entered = "".to_owned();
        let name = if entered.trim().is_empty() {
            default_name
        } else {
            entered
        };
        assert_eq!(name, "dev");
    }

    #[test]
    fn formats_compact_project_picker_row_without_path() {
        let project = Project {
            name: "api".into(),
            path: PathBuf::from("/Users/example/dev/api"),
            template_project: None,
            branch: Some("main".into()),
            is_worktree: false,
        };
        let mut metadata = HashMap::new();
        metadata.insert(
            project.path.clone(),
            ProjectMetadata {
                project: project.clone(),
                status: "dirty".into(),
                status_checked_at: unix_timestamp().unwrap(),
            },
        );
        assert_eq!(
            project_picker_entry_cached(&&project, false, &metadata),
            "api\tapi\tmain\tdirty\trepo"
        );
    }

    #[test]
    fn formats_wide_project_picker_row_with_path() {
        let project = Project {
            name: "api".into(),
            path: PathBuf::from("/Users/example/dev/api"),
            template_project: None,
            branch: Some("main".into()),
            is_worktree: false,
        };
        assert!(
            project_picker_entry_cached(&&project, true, &HashMap::new())
                .ends_with("\t/Users/example/dev/api")
        );
    }

    #[test]
    fn worktree_remove_refuses_dirty_without_force() {
        let directory = tempdir().unwrap();
        fs::create_dir_all(directory.path().join(".git")).unwrap();
        fs::write(directory.path().join("changed.txt"), "changed").unwrap();
        let project = Project {
            name: "feature".into(),
            path: directory.path().to_owned(),
            template_project: Some("primary".into()),
            branch: Some("feature".into()),
            is_worktree: true,
        };
        assert!(project.is_worktree);
        assert!(is_dirty(&project.path));
    }

    #[test]
    fn config_search_includes_base_and_both_overlay_layers() {
        let paths = Paths {
            config_dir: PathBuf::from("/tmp/devx"),
        };
        let project = Project {
            name: "api".into(),
            path: PathBuf::from("/tmp/api"),
            template_project: None,
            branch: None,
            is_worktree: false,
        };
        let file = ManagedFile {
            project: "api".into(),
            destination: PathBuf::from("src/bootstrap.yml"),
        };
        let candidates = [
            project.path.join(&file.destination),
            paths.global_overlays_dir().join(&file.destination),
            paths.overlays_dir(&file.project).join(&file.destination),
        ];
        assert_eq!(candidates[0], PathBuf::from("/tmp/api/src/bootstrap.yml"));
        assert_eq!(
            candidates[1],
            PathBuf::from("/tmp/devx/configs/global/src/bootstrap.yml")
        );
        assert_eq!(
            candidates[2],
            PathBuf::from("/tmp/devx/configs/api/src/bootstrap.yml")
        );
    }

    #[test]
    fn workspace_defaults_to_enabled_lazygit() {
        let config = Config::default();
        assert!(config.workspace.enabled);
        assert_eq!(config.workspace.vcs, ["lazygit"]);
    }

    #[test]
    fn default_raycast_terminal_runs_the_picker_once_and_keeps_failures_visible() {
        let launcher = default_raycast_terminal();
        let command = launcher.last().unwrap();
        assert_eq!(&launcher[..4], ["open", "-n", "-a", "Ghostty"]);
        assert_eq!(launcher[7], "-ilc");
        assert_eq!(
            command,
            "{command}; status=$?; if (( status != 0 )); then print -u2 \"devx failed with status $status\"; read \"?Press Enter to close...\"; fi; exit $status"
        );
        assert!(!command.contains("exec {command}"));
    }

    #[test]
    fn load_config_migrates_the_legacy_raycast_launcher() {
        let directory = tempdir().unwrap();
        let paths = Paths {
            config_dir: directory.path().join("devx"),
        };
        let mut config = Config {
            ..Config::default()
        };
        config.launchers.raycast_terminal = vec![
            "open".into(),
            "-a".into(),
            "Ghostty".into(),
            "--args".into(),
            "-e".into(),
            "zsh".into(),
            "-lc".into(),
            "exec {command}".into(),
        ];
        save_config(&paths, &config).unwrap();

        let loaded = load_config(&paths).unwrap();

        assert_eq!(
            loaded.launchers.raycast_terminal,
            default_raycast_terminal()
        );
        let saved: Config =
            toml::from_str(&fs::read_to_string(paths.config_file()).unwrap()).unwrap();
        assert_eq!(saved.launchers.raycast_terminal, default_raycast_terminal());
    }

    #[test]
    fn load_config_migrates_the_noninteractive_raycast_launcher() {
        let directory = tempdir().unwrap();
        let paths = Paths {
            config_dir: directory.path().join("devx"),
        };
        let mut config = Config {
            ..Config::default()
        };
        config.launchers.raycast_terminal = vec![
            "open".into(),
            "-n".into(),
            "-a".into(),
            "Ghostty".into(),
            "--args".into(),
            "-e".into(),
            "zsh".into(),
            "-lc".into(),
            "{command}; status=$?; if (( status != 0 )); then print -u2 \"devx failed with status $status\"; read \"?Press Enter to close...\"; fi; exit $status".into(),
        ];
        save_config(&paths, &config).unwrap();

        let loaded = load_config(&paths).unwrap();

        assert_eq!(
            loaded.launchers.raycast_terminal,
            default_raycast_terminal()
        );
    }

    #[test]
    fn quotes_vcs_tokens_for_workspace_shell_commands() {
        assert_eq!(vcs_command(&["git".into(), "gui".into()]), "'git' 'gui'");
    }

    #[test]
    fn ghostty_workspace_uses_login_zsh_for_the_vcs_command() {
        assert_eq!(
            ghostty_vcs_command("'lazygit'"),
            "zsh -ilc ''\\''lazygit'\\'''"
        );
    }

    #[test]
    fn ghostty_workspace_uses_a_front_window_tab_by_default() {
        let script =
            ghostty_workspace_script(Path::new("/tmp/project"), "zsh -ilc 'lazygit'", true);
        assert!(script.contains("new tab in target_window"));
        assert!(script.contains("set target_window to front window"));
    }

    #[test]
    fn ghostty_workspace_can_disable_tabs() {
        let script =
            ghostty_workspace_script(Path::new("/tmp/project"), "zsh -ilc 'lazygit'", false);
        assert!(!script.contains("new tab in target_window"));
        assert!(script.contains("new window with configuration"));
    }

    fn init_branch_test_repo(path: &Path) {
        fs::create_dir_all(path).unwrap();
        run_git(path, ["init", "--initial-branch", "main"]).unwrap();
        run_git(path, ["config", "user.email", "devx@example.test"]).unwrap();
        run_git(path, ["config", "user.name", "devx test"]).unwrap();
        fs::write(path.join("README"), "test\n").unwrap();
        run_git(path, ["add", "README"]).unwrap();
        run_git(path, ["commit", "-m", "initial"]).unwrap();
    }

    fn setup_clone_with_origin(directory: &Path) -> (PathBuf, PathBuf) {
        let source = directory.join("source");
        let remote = directory.join("remote.git");
        let clone = directory.join("clone");
        init_branch_test_repo(&source);
        run_git(
            &source,
            [
                "init",
                "--bare",
                "--initial-branch",
                "main",
                remote.to_str().unwrap(),
            ],
        )
        .unwrap();
        run_git(
            &source,
            ["remote", "add", "origin", remote.to_str().unwrap()],
        )
        .unwrap();
        run_git(&source, ["push", "origin", "main"]).unwrap();
        run_git(&source, ["checkout", "-b", "release"]).unwrap();
        fs::write(source.join("release.txt"), "release\n").unwrap();
        run_git(&source, ["add", "release.txt"]).unwrap();
        run_git(&source, ["commit", "-m", "release"]).unwrap();
        run_git(&source, ["push", "origin", "release"]).unwrap();
        run_git(&source, ["checkout", "main"]).unwrap();
        run_git(
            &source,
            ["clone", remote.to_str().unwrap(), clone.to_str().unwrap()],
        )
        .unwrap();
        run_git(&clone, ["remote", "set-head", "origin", "main"]).unwrap();
        (source, clone)
    }

    #[test]
    fn branches_cli_accepts_project_fetch_and_json() {
        let cli = Cli::try_parse_from(["devx", "branches", "api", "--fetch", "--json"]).unwrap();
        assert!(matches!(
            cli.command,
            Commands::Branches(BranchesArgs { project: Some(project), fetch: true, json: true }) if project == "api"
        ));
    }

    #[test]
    fn branches_lists_local_and_origin_refs_without_origin_head() {
        let directory = tempdir().unwrap();
        let (_, clone) = setup_clone_with_origin(directory.path());
        run_git(&clone, ["branch", "local-only"]).unwrap();
        let clone = fs::canonicalize(clone).unwrap();

        assert_eq!(
            git_output(&clone, ["symbolic-ref", "refs/remotes/origin/HEAD"]).unwrap(),
            "refs/remotes/origin/main"
        );
        let listing = list_branches(&clone, false).unwrap();

        assert_eq!(listing.repository, clone);
        assert_eq!(listing.current.as_deref(), Some("main"));
        assert_eq!(listing.local, ["local-only", "main"]);
        assert_eq!(listing.origin, ["main", "release"]);
    }

    #[test]
    fn branches_reports_null_current_for_detached_head() {
        let directory = tempdir().unwrap();
        let (_, clone) = setup_clone_with_origin(directory.path());
        run_git(&clone, ["checkout", "--detach"]).unwrap();
        let clone = fs::canonicalize(clone).unwrap();

        let listing = list_branches(&clone, false).unwrap();

        assert_eq!(listing.current, None);
        assert!(branches_json(&listing).starts_with(&format!(
            "{{\"repository\":\"{}\",\"current\":null,",
            clone.display()
        )));
    }

    #[test]
    fn branches_fetch_refreshes_origin_refs_from_bare_remote() {
        let directory = tempdir().unwrap();
        let (source, clone) = setup_clone_with_origin(directory.path());
        run_git(&source, ["checkout", "-b", "remote-new"]).unwrap();
        fs::write(source.join("new.txt"), "new\n").unwrap();
        run_git(&source, ["add", "new.txt"]).unwrap();
        run_git(&source, ["commit", "-m", "new"]).unwrap();
        run_git(&source, ["push", "origin", "remote-new"]).unwrap();
        run_git(&source, ["push", "origin", "--delete", "release"]).unwrap();

        let before = list_branches(&clone, false).unwrap();
        assert_eq!(before.origin, ["main", "release"]);

        let after = list_branches(&clone, true).unwrap();
        assert_eq!(after.origin, ["main", "remote-new"]);
    }

    #[test]
    fn branches_fetch_requires_origin_remote() {
        let directory = tempdir().unwrap();
        let repository = directory.path().join("local");
        init_branch_test_repo(&repository);

        let error = list_branches(&repository, true).unwrap_err();

        assert!(error.to_string().contains("has no 'origin' remote"));
    }

    #[test]
    fn branches_resolves_project_paths_and_registered_names() {
        let directory = tempdir().unwrap();
        let (_, clone) = setup_clone_with_origin(directory.path());
        let clone = fs::canonicalize(clone).unwrap();
        let nested = clone.join("nested");
        fs::create_dir(&nested).unwrap();
        let paths = Paths {
            config_dir: directory.path().join("devx"),
        };

        assert_eq!(
            resolve_repository(Some(nested.to_str().unwrap()), &paths).unwrap(),
            clone
        );

        let config = Config {
            projects: vec![Project {
                name: "api".into(),
                path: clone.clone(),
                template_project: None,
                branch: None,
                is_worktree: false,
            }],
            ..Config::default()
        };
        save_config(&paths, &config).unwrap();

        assert_eq!(resolve_repository(Some("api"), &paths).unwrap(), clone);
        assert!(resolve_repository(Some("missing"), &paths).is_err());
    }

    #[test]
    fn branches_json_and_human_output_mark_current_branch() {
        let listing = BranchListing {
            repository: PathBuf::from("/tmp/repo \"quoted\""),
            current: Some("feature/x".into()),
            local: vec!["feature/x".into(), "main".into()],
            origin: vec!["main".into(), "release".into()],
        };

        assert_eq!(
            branches_json(&listing),
            r#"{"repository":"/tmp/repo \"quoted\"","current":"feature/x","local":["feature/x","main"],"origin":["main","release"]}"#
        );
        let human = format_branch_listing(&listing);
        assert!(human.contains("Local\n* feature/x\n  main\n"));
        assert!(human.contains("Origin\n  main\n  release\n"));
    }

    fn setup_worktree_test_paths(directory: &Path, clone: &Path) -> Paths {
        let paths = Paths {
            config_dir: directory.join("devx"),
        };
        let config = Config {
            projects: vec![Project {
                name: "api".into(),
                path: clone.to_owned(),
                template_project: None,
                branch: None,
                is_worktree: false,
            }],
            ..Config::default()
        };
        save_config(&paths, &config).unwrap();
        save_cache(&paths, &config).unwrap();
        paths
    }

    #[test]
    fn worktree_create_cli_accepts_existing_flag() {
        let cli = Cli::try_parse_from([
            "devx",
            "worktree",
            "create",
            "api",
            "release",
            "--existing",
            "--name",
            "rel",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Commands::Worktree(WorktreeCommand::Create { existing: true, .. })
        ));
    }

    #[test]
    fn worktree_create_existing_local_branch_checks_out_its_commit_without_fetching() {
        let directory = tempdir().unwrap();
        let (_, clone) = setup_clone_with_origin(directory.path());
        run_git(&clone, ["branch", "release", "origin/release"]).unwrap();
        let release_commit = git_output(&clone, ["rev-parse", "release"]).unwrap();
        let main_commit = git_output(&clone, ["rev-parse", "main"]).unwrap();
        assert_ne!(release_commit, main_commit);
        run_git(
            &clone,
            ["remote", "set-url", "origin", "/nonexistent/remote"],
        )
        .unwrap();
        let paths = setup_worktree_test_paths(directory.path(), &clone);

        worktree_create(
            "api".into(),
            "release".into(),
            Some("api-release".into()),
            true,
            true,
            true,
            &paths,
        )
        .unwrap();

        let destination = directory.path().join(".worktrees/api/release");
        assert_eq!(
            git_output(&destination, ["branch", "--show-current"]).unwrap(),
            "release"
        );
        assert_eq!(
            git_output(&destination, ["rev-parse", "HEAD"]).unwrap(),
            release_commit
        );
        assert_eq!(
            git_output(&clone, ["rev-parse", "release"]).unwrap(),
            release_commit
        );
        let config = load_config(&paths).unwrap();
        assert!(config.projects.iter().any(|project| {
            project.name == "api-release"
                && project.path == destination
                && project.branch.as_deref() == Some("release")
                && project.template_project.as_deref() == Some("api")
        }));
    }

    #[test]
    fn worktree_create_existing_origin_branch_creates_tracking_branch_without_fetching() {
        let directory = tempdir().unwrap();
        let (_, clone) = setup_clone_with_origin(directory.path());
        let origin_release = git_output(&clone, ["rev-parse", "origin/release"]).unwrap();
        let main_commit = git_output(&clone, ["rev-parse", "main"]).unwrap();
        assert_ne!(origin_release, main_commit);
        assert!(!git_ref_exists(&clone, "refs/heads/release").unwrap());
        run_git(
            &clone,
            ["remote", "set-url", "origin", "/nonexistent/remote"],
        )
        .unwrap();
        let paths = setup_worktree_test_paths(directory.path(), &clone);

        worktree_create(
            "api".into(),
            "release".into(),
            Some("api-release".into()),
            true,
            true,
            true,
            &paths,
        )
        .unwrap();

        let destination = directory.path().join(".worktrees/api/release");
        assert_eq!(
            git_output(&destination, ["branch", "--show-current"]).unwrap(),
            "release"
        );
        assert_eq!(
            git_output(&destination, ["rev-parse", "HEAD"]).unwrap(),
            origin_release
        );
        assert_eq!(
            git_output(&destination, ["rev-parse", "--abbrev-ref", "@{upstream}"]).unwrap(),
            "origin/release"
        );
        assert_eq!(
            git_output(&clone, ["rev-parse", "refs/heads/release"]).unwrap(),
            origin_release
        );
    }

    #[test]
    fn worktree_create_existing_missing_branch_errors() {
        let directory = tempdir().unwrap();
        let (_, clone) = setup_clone_with_origin(directory.path());
        let paths = setup_worktree_test_paths(directory.path(), &clone);

        let error = worktree_create(
            "api".into(),
            "missing".into(),
            None,
            true,
            true,
            true,
            &paths,
        )
        .unwrap_err();

        let message = error.to_string();
        assert!(message.contains("missing"), "{message}");
        assert!(message.contains("origin/missing"), "{message}");
        assert!(!directory.path().join(".worktrees/api/missing").exists());
    }

    #[cfg(unix)]
    #[test]
    fn worktree_create_existing_branch_rollback_preserves_local_branch() {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempdir().unwrap();
        let (_, clone) = setup_clone_with_origin(directory.path());
        run_git(&clone, ["branch", "release", "origin/release"]).unwrap();
        let release_commit = git_output(&clone, ["rev-parse", "release"]).unwrap();
        let paths = setup_worktree_test_paths(directory.path(), &clone);
        let permissions = fs::metadata(&paths.config_dir).unwrap().permissions();
        let mut readonly = permissions.clone();
        readonly.set_mode(0o555);
        fs::set_permissions(&paths.config_dir, readonly).unwrap();

        let result = worktree_create(
            "api".into(),
            "release".into(),
            Some("api-release".into()),
            true,
            true,
            true,
            &paths,
        );

        fs::set_permissions(&paths.config_dir, permissions).unwrap();
        let error = result.unwrap_err().to_string();
        assert!(error.contains("worktree registration failed"), "{error}");
        assert!(
            error.contains("existing local branch was preserved"),
            "{error}"
        );
        assert!(!directory.path().join(".worktrees/api/release").exists());
        assert_eq!(
            git_output(&clone, ["rev-parse", "release"]).unwrap(),
            release_commit
        );
        let config = load_config(&paths).unwrap();
        assert!(
            !config
                .projects
                .iter()
                .any(|project| project.name == "api-release")
        );
    }

    #[test]
    fn worktree_create_new_branch_still_fetches_and_creates_from_origin_default() {
        let directory = tempdir().unwrap();
        let (source, clone) = setup_clone_with_origin(directory.path());
        fs::write(source.join("next.txt"), "next\n").unwrap();
        run_git(&source, ["add", "next.txt"]).unwrap();
        run_git(&source, ["commit", "-m", "next"]).unwrap();
        run_git(&source, ["push", "origin", "main"]).unwrap();
        let latest_main = git_output(&source, ["rev-parse", "main"]).unwrap();
        assert_ne!(
            latest_main,
            git_output(&clone, ["rev-parse", "origin/main"]).unwrap()
        );
        let paths = setup_worktree_test_paths(directory.path(), &clone);

        worktree_create(
            "api".into(),
            "feature/login".into(),
            None,
            false,
            true,
            true,
            &paths,
        )
        .unwrap();

        let destination = directory.path().join(".worktrees/api/feature-login");
        assert_eq!(
            git_output(&destination, ["branch", "--show-current"]).unwrap(),
            "feature/login"
        );
        assert_eq!(
            git_output(&destination, ["rev-parse", "HEAD"]).unwrap(),
            latest_main
        );
        assert_eq!(
            git_output(&clone, ["rev-parse", "refs/heads/feature/login"]).unwrap(),
            latest_main
        );
        let config = load_config(&paths).unwrap();
        assert!(config.projects.iter().any(|project| {
            project.name == "api-feature-login"
                && project.path == destination
                && project.branch.as_deref() == Some("feature/login")
        }));
    }
}
