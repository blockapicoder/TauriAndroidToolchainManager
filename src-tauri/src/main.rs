#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File, OpenOptions},
    io::{BufReader, Read, Write},
    net::TcpStream,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Arc, Mutex},
    thread,
    time::{SystemTime, UNIX_EPOCH},
};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[derive(Default)]
struct AppState {
    task: Mutex<TaskState>,
}

#[derive(Default, Clone, Serialize)]
struct TaskState {
    running: bool,
    task: Option<String>,
    pid: Option<u32>,
    exit_code: Option<i32>,
    selected_dir: Option<String>,
    stdout_log: Option<String>,
    stderr_log: Option<String>,
    message: String,
}

#[derive(Serialize)]
struct ToolStatus {
    name: &'static str,
    path: String,
    found: bool,
    required: bool,
}

#[derive(Serialize)]
struct DirectoryStatus {
    install_dir: String,
    ready: bool,
    tools: Vec<ToolStatus>,
    generated_files: Vec<ToolStatus>,
}

#[derive(Default, Clone, Serialize, Deserialize)]
#[serde(default)]
struct BuildConfig {
    install_dir: String,
    toolchain_dir: String,
    project_dir: String,
    output_dir: String,
    app_name: String,
    app_identifier: String,
    create_parent_dir: String,
    create_project_name: String,
    selected_app_id: String,
    apps: Vec<AppConfig>,
}

#[derive(Serialize)]
struct DistStatus {
    project_dir: String,
    dist_dir: String,
    ready: bool,
    message: String,
}

#[derive(Default, Clone, Serialize, Deserialize)]
#[serde(default)]
struct AppConfig {
    id: String,
    name: String,
    project_dir: String,
    app_identifier: String,
    output_dir: String,
}

#[tauri::command]
fn choose_directory() -> Option<String> {
    rfd::FileDialog::new()
        .set_title("Choisir le dossier de la toolchain Android")
        .pick_folder()
        .map(|p| p.to_string_lossy().to_string())
}

#[tauri::command]
fn inspect_directory(path: String) -> Result<DirectoryStatus, String> {
    Ok(inspect_path(&normalize_toolchain_root(Path::new(&path))))
}

#[tauri::command]
fn load_build_config() -> BuildConfig {
    for path in config_paths() {
        if let Ok(text) = fs::read_to_string(path) {
            if let Ok(config) = serde_json::from_str(&text) {
                return config;
            }
        }
    }
    BuildConfig::default()
}

#[tauri::command]
fn save_build_config(config: BuildConfig) -> Result<(), String> {
    let apps = normalize_apps(config.apps, &config.project_dir, &config.app_name, &config.app_identifier, &config.output_dir);
    let selected_app_id = if config.selected_app_id.trim().is_empty() {
        apps.first().map(|app| app.id.clone()).unwrap_or_default()
    } else {
        config.selected_app_id.trim().to_string()
    };
    let normalized = BuildConfig {
        install_dir: normalize_config_path(&config.install_dir),
        toolchain_dir: normalize_config_path(&config.toolchain_dir),
        project_dir: config.project_dir.trim().to_string(),
        output_dir: config.output_dir.trim().to_string(),
        app_name: default_if_empty(&config.app_name, "Generated Android App"),
        app_identifier: default_if_empty(&config.app_identifier, "com.generated.androidapp"),
        create_parent_dir: config.create_parent_dir.trim().to_string(),
        create_project_name: default_if_empty(&config.create_project_name, "my-vite-app"),
        selected_app_id,
        apps,
    };
    let text = serde_json::to_string_pretty(&normalized)
        .map_err(|e| format!("Impossible de serialiser la config: {e}"))?;

    let mut last_error = None;
    for path in config_paths() {
        if let Some(parent) = path.parent() {
            if let Err(error) = fs::create_dir_all(parent) {
                last_error = Some(error.to_string());
                continue;
            }
        }
        match fs::write(&path, &text) {
            Ok(_) => return Ok(()),
            Err(error) => last_error = Some(error.to_string()),
        }
    }

    Err(format!(
        "Impossible d'enregistrer la config: {}",
        last_error.unwrap_or_else(|| "aucun chemin disponible".to_string())
    ))
}

#[tauri::command]
fn start_install(
    path: String,
    state: tauri::State<'_, Arc<AppState>>,
) -> Result<TaskStateWithLogs, String> {
    let install_dir = PathBuf::from(path.trim());
    if install_dir.as_os_str().is_empty() {
        return Err("Choisis d'abord un dossier d'installation.".to_string());
    }

    {
        let current = state.task.lock().map_err(|_| "Etat interne verrouille.".to_string())?;
        if current.running {
            return Err("Une installation est deja en cours.".to_string());
        }
    }

    fs::create_dir_all(&install_dir).map_err(|e| format!("Impossible de creer le dossier: {e}"))?;
    let logs_dir = app_log_dir()?;

    let stamp = timestamp()?;
    let stdout_log = logs_dir.join(format!("install-{stamp}.out.log"));
    let stderr_log = logs_dir.join(format!("install-{stamp}.err.log"));

    let state_for_thread = Arc::clone(&state);
    let install_dir_string = install_dir.to_string_lossy().to_string();
    let stdout_string = stdout_log.to_string_lossy().to_string();
    let stderr_string = stderr_log.to_string_lossy().to_string();
    let install_args = RustInstallArgs {
        install_dir: install_dir.clone(),
        stdout_log: stdout_log.clone(),
        stderr_log: stderr_log.clone(),
    };

    {
        let mut current = state.task.lock().map_err(|_| "Etat interne verrouille.".to_string())?;
        *current = TaskState {
            running: true,
            task: Some("Installation de la toolchain Tauri Android".to_string()),
            pid: None,
            exit_code: None,
            selected_dir: Some(install_dir_string.clone()),
            stdout_log: Some(stdout_string.clone()),
            stderr_log: Some(stderr_string.clone()),
            message: "Installation lancee depuis Rust.".to_string(),
        };
    }

    thread::spawn(move || {
        let result = run_rust_install(install_args);
        let exit = if result.is_ok() { 0 } else { -1 };
        if let Ok(mut current) = state_for_thread.task.lock() {
            current.running = false;
            current.exit_code = Some(exit);
            current.message = if let Err(error) = result {
                format!("Installation terminee avec erreur: {error}")
            } else {
                "Installation terminee.".to_string()
            };
        }
    });

    status(state)
}

#[tauri::command]
fn start_build(
    toolchain_dir: String,
    project_dir: String,
    output_dir: String,
    app_name: String,
    app_identifier: String,
    state: tauri::State<'_, Arc<AppState>>,
) -> Result<TaskStateWithLogs, String> {
    let toolchain_dir = normalize_toolchain_root(&PathBuf::from(toolchain_dir.trim()));
    let project_dir = PathBuf::from(project_dir.trim());
    let output_dir = PathBuf::from(output_dir.trim());
    let app_name = default_if_empty(&app_name, "Generated Android App");
    let app_identifier = default_if_empty(&app_identifier, "com.generated.androidapp");

    if toolchain_dir.as_os_str().is_empty()
        || project_dir.as_os_str().is_empty()
        || output_dir.as_os_str().is_empty()
    {
        return Err("Choisis la toolchain, le projet et le dossier de sortie.".to_string());
    }

    if !inspect_path(&toolchain_dir).ready {
        return Err("La toolchain choisie est incomplete. Lance d'abord le telechargement.".to_string());
    }

    let is_tauri_project = project_dir.join("package.json").exists() && project_dir.join("src-tauri").exists();
    let is_vite_project = is_vite_project(&project_dir);
    let effective_project_dir = if is_tauri_project {
        project_dir.clone()
    } else if is_vite_project {
        project_dir.clone()
    } else {
        project_dir.clone()
    };
    let is_web_dist = is_vite_project || (effective_project_dir.join("index.html").exists() && !effective_project_dir.join("package.json").exists());
    if !is_tauri_project && !is_web_dist {
        return Err(
            "Choisis soit un projet Tauri complet, soit un dossier dist avec index.html.".to_string(),
        );
    }

    {
        let current = state.task.lock().map_err(|_| "Etat interne verrouille.".to_string())?;
        if current.running {
            return Err("Une tache est deja en cours.".to_string());
        }
    }

    fs::create_dir_all(&output_dir)
        .map_err(|e| format!("Impossible de creer le dossier de sortie: {e}"))?;
    let logs_dir = app_log_dir()?;

    let stamp = timestamp()?;
    let stdout_log = logs_dir.join(format!("build-{stamp}.out.log"));
    let stderr_log = logs_dir.join(format!("build-{stamp}.err.log"));

    let state_for_thread = Arc::clone(&state);
    let toolchain_dir_string = toolchain_dir.to_string_lossy().to_string();
    let stdout_string = stdout_log.to_string_lossy().to_string();
    let stderr_string = stderr_log.to_string_lossy().to_string();
    let build_args = RustBuildArgs {
        toolchain_dir: toolchain_dir.clone(),
        project_dir: effective_project_dir.clone(),
        output_dir: output_dir.clone(),
        app_name,
        app_identifier,
        stdout_log: stdout_log.clone(),
        stderr_log: stderr_log.clone(),
    };

    {
        let mut current = state.task.lock().map_err(|_| "Etat interne verrouille.".to_string())?;
        *current = TaskState {
            running: true,
            task: Some("Build Tauri Android".to_string()),
            pid: None,
            exit_code: None,
            selected_dir: Some(toolchain_dir_string),
            stdout_log: Some(stdout_string),
            stderr_log: Some(stderr_string),
            message: "Build lance depuis Rust.".to_string(),
        };
    }

    thread::spawn(move || {
        let result = run_rust_build(build_args);
        let exit = if result.is_ok() { 0 } else { -1 };
        if let Err(error) = &result {
            let _ = append_log(&stderr_log, &format!("\nError {error}\n"));
        }
        if let Ok(mut current) = state_for_thread.task.lock() {
            current.running = false;
            current.exit_code = Some(exit);
            current.message = if let Err(error) = result {
                format!("Build termine avec erreur: {error}")
            } else {
                "Build termine. Les fichiers ont ete copies dans le dossier de sortie.".to_string()
            };
        }
    });

    status(state)
}

#[tauri::command]
fn start_build_exe(
    toolchain_dir: String,
    project_dir: String,
    output_dir: String,
    app_name: String,
    app_identifier: String,
    state: tauri::State<'_, Arc<AppState>>,
) -> Result<TaskStateWithLogs, String> {
    let toolchain_dir = normalize_toolchain_root(&PathBuf::from(toolchain_dir.trim()));
    let project_dir = PathBuf::from(project_dir.trim());
    let output_dir = PathBuf::from(output_dir.trim());
    let app_name = default_if_empty(&app_name, "Generated Desktop App");
    let app_identifier = default_if_empty(&app_identifier, "com.generated.desktopapp");

    if toolchain_dir.as_os_str().is_empty()
        || project_dir.as_os_str().is_empty()
        || output_dir.as_os_str().is_empty()
    {
        return Err("Choisis la toolchain, le projet et le dossier de sortie.".to_string());
    }

    if !inspect_path(&toolchain_dir).ready {
        return Err("La toolchain choisie est incomplete. Lance d'abord le telechargement.".to_string());
    }

    let is_tauri_project = project_dir.join("package.json").exists() && project_dir.join("src-tauri").exists();
    let is_vite_project = is_vite_project(&project_dir);
    let effective_project_dir = if is_tauri_project {
        project_dir.clone()
    } else if is_vite_project {
        project_dir.clone()
    } else {
        project_dir.clone()
    };
    let is_web_dist = is_vite_project || (effective_project_dir.join("index.html").exists() && !effective_project_dir.join("package.json").exists());
    if !is_tauri_project && !is_web_dist {
        return Err(
            "Choisis soit un projet Tauri complet, soit un dossier dist avec index.html.".to_string(),
        );
    }

    {
        let current = state.task.lock().map_err(|_| "Etat interne verrouille.".to_string())?;
        if current.running {
            return Err("Une tache est deja en cours.".to_string());
        }
    }

    fs::create_dir_all(&output_dir)
        .map_err(|e| format!("Impossible de creer le dossier de sortie: {e}"))?;
    let logs_dir = app_log_dir()?;

    let stamp = timestamp()?;
    let stdout_log = logs_dir.join(format!("build-exe-{stamp}.out.log"));
    let stderr_log = logs_dir.join(format!("build-exe-{stamp}.err.log"));

    let state_for_thread = Arc::clone(&state);
    let toolchain_dir_string = toolchain_dir.to_string_lossy().to_string();
    let stdout_string = stdout_log.to_string_lossy().to_string();
    let stderr_string = stderr_log.to_string_lossy().to_string();
    let build_args = RustBuildExeArgs {
        toolchain_dir: toolchain_dir.clone(),
        project_dir: effective_project_dir.clone(),
        output_dir: output_dir.clone(),
        app_name,
        app_identifier,
        stdout_log: stdout_log.clone(),
        stderr_log: stderr_log.clone(),
    };

    {
        let mut current = state.task.lock().map_err(|_| "Etat interne verrouille.".to_string())?;
        *current = TaskState {
            running: true,
            task: Some("Build Tauri Windows EXE".to_string()),
            pid: None,
            exit_code: None,
            selected_dir: Some(toolchain_dir_string),
            stdout_log: Some(stdout_string),
            stderr_log: Some(stderr_string),
            message: "Build EXE lance depuis Rust.".to_string(),
        };
    }

    thread::spawn(move || {
        let result = run_rust_build_exe(build_args);
        let exit = if result.is_ok() { 0 } else { -1 };
        if let Err(error) = &result {
            let _ = append_log(&stderr_log, &format!("\nError {error}\n"));
        }
        if let Ok(mut current) = state_for_thread.task.lock() {
            current.running = false;
            current.exit_code = Some(exit);
            current.message = if let Err(error) = result {
                format!("Build EXE termine avec erreur: {error}")
            } else {
                "Build EXE termine. Les fichiers ont ete copies dans le dossier de sortie.".to_string()
            };
        }
    });

    status(state)
}

#[tauri::command]
fn create_vite_project(
    toolchain_dir: String,
    parent_dir: String,
    project_name: String,
    state: tauri::State<'_, Arc<AppState>>,
) -> Result<TaskStateWithLogs, String> {
    let toolchain_dir = normalize_toolchain_root(&PathBuf::from(toolchain_dir.trim()));
    let parent_dir = PathBuf::from(parent_dir.trim());
    let project_name = sanitize_project_name(&project_name);

    if toolchain_dir.as_os_str().is_empty() || parent_dir.as_os_str().is_empty() {
        return Err("Choisis la toolchain et le dossier parent du projet.".to_string());
    }
    if !inspect_path(&toolchain_dir).ready {
        return Err("La toolchain choisie est incomplete. Lance d'abord le telechargement.".to_string());
    }
    let npm = toolchain_dir.join("runtimes").join("nodejs").join("npm.cmd");
    if !npm.exists() {
        return Err(format!("Node/npm portable introuvable: {}", npm.display()));
    }
    if project_name.is_empty() {
        return Err("Donne un nom au projet.".to_string());
    }

    {
        let current = state.task.lock().map_err(|_| "Etat interne verrouille.".to_string())?;
        if current.running {
            return Err("Une tache est deja en cours.".to_string());
        }
    }

    let project_dir = parent_dir.join(&project_name);
    if project_dir.exists() && fs::read_dir(&project_dir).map_err(|e| e.to_string())?.next().is_some() {
        return Err("Le dossier du projet existe deja et n'est pas vide.".to_string());
    }

    create_vite_files(&project_dir, &project_name)?;
    let logs_dir = app_log_dir()?;

    let stamp = timestamp()?;
    let stdout_log = logs_dir.join(format!("create-{stamp}.out.log"));
    let stderr_log = logs_dir.join(format!("create-{stamp}.err.log"));
    let stdout_file = File::create(&stdout_log).map_err(|e| format!("Log stdout impossible: {e}"))?;
    let stderr_file = File::create(&stderr_log).map_err(|e| format!("Log stderr impossible: {e}"))?;
    append_log(&stdout_log, &format!("Creation du projet Vite: {}\nInstallation npm avec: {}\n", project_dir.display(), npm.display()))?;

    let mut command = Command::new(&npm);
    command
        .arg("install")
        .current_dir(&project_dir)
        .stdout(Stdio::from(stdout_file))
        .stderr(Stdio::from(stderr_file))
        .envs(build_env(&toolchain_dir));
    let mut child = hide_command_window(&mut command)
        .spawn()
        .map_err(|e| format!("Impossible de lancer npm install: {e}"))?;

    let pid = child.id();
    let state_for_thread = Arc::clone(&state);
    let project_dir_string = project_dir.to_string_lossy().to_string();
    let stdout_string = stdout_log.to_string_lossy().to_string();
    let stderr_string = stderr_log.to_string_lossy().to_string();

    {
        let mut current = state.task.lock().map_err(|_| "Etat interne verrouille.".to_string())?;
        *current = TaskState {
            running: true,
            task: Some("Creation projet Vite TypeScript".to_string()),
            pid: Some(pid),
            exit_code: None,
            selected_dir: Some(project_dir_string),
            stdout_log: Some(stdout_string),
            stderr_log: Some(stderr_string),
            message: "Projet cree, installation npm lancee.".to_string(),
        };
    }

    thread::spawn(move || {
        let exit = child.wait().ok().and_then(|s| s.code()).unwrap_or(-1);
        if let Ok(mut current) = state_for_thread.task.lock() {
            current.running = false;
            current.exit_code = Some(exit);
            current.message = if exit == 0 {
                "Projet Vite TypeScript pret.".to_string()
            } else {
                format!("Creation terminee avec le code npm {exit}.")
            };
        }
    });

    status(state)
}

#[tauri::command]
fn inspect_vite_dist(project_dir: String) -> Result<DistStatus, String> {
    let project_dir = PathBuf::from(project_dir.trim());
    if project_dir.as_os_str().is_empty() {
        return Ok(DistStatus {
            project_dir: String::new(),
            dist_dir: String::new(),
            ready: false,
            message: "Aucune application selectionnee.".to_string(),
        });
    }

    let dist_dir = if is_vite_project(&project_dir) {
        project_dir.join("dist")
    } else if project_dir.file_name().and_then(|name| name.to_str()) == Some("dist") {
        project_dir.clone()
    } else {
        project_dir.join("dist")
    };
    let ready = dist_dir.join("index.html").exists();
    Ok(DistStatus {
        project_dir: project_dir.to_string_lossy().to_string(),
        dist_dir: dist_dir.to_string_lossy().to_string(),
        ready,
        message: if ready {
            "Le repertoire dist est pret.".to_string()
        } else {
            "Le repertoire dist/index.html est introuvable. Il sera construit automatiquement pendant Builder APK/AAB ou Builder Exe, ou maintenant avec Builder dist.".to_string()
        },
    })
}

#[tauri::command]
fn start_vite_build(
    toolchain_dir: String,
    project_dir: String,
    state: tauri::State<'_, Arc<AppState>>,
) -> Result<TaskStateWithLogs, String> {
    let toolchain_dir = normalize_toolchain_root(&PathBuf::from(toolchain_dir.trim()));
    let project_dir = PathBuf::from(project_dir.trim());

    if toolchain_dir.as_os_str().is_empty() || project_dir.as_os_str().is_empty() {
        return Err("Choisis la toolchain et une application enregistree.".to_string());
    }
    if !inspect_path(&toolchain_dir).ready {
        return Err("La toolchain choisie est incomplete. Lance d'abord le telechargement.".to_string());
    }
    validate_vite_project(&project_dir)?;
    let npm = toolchain_dir.join("runtimes").join("nodejs").join("npm.cmd");
    if !npm.exists() {
        return Err(format!("Node/npm portable introuvable: {}", npm.display()));
    }

    {
        let current = state.task.lock().map_err(|_| "Etat interne verrouille.".to_string())?;
        if current.running {
            return Err("Une tache est deja en cours.".to_string());
        }
    }

    let logs_dir = app_log_dir()?;
    let stamp = timestamp()?;
    let stdout_log = logs_dir.join(format!("vite-build-{stamp}.out.log"));
    let stderr_log = logs_dir.join(format!("vite-build-{stamp}.err.log"));
    let stdout_file = File::create(&stdout_log).map_err(|e| format!("Log stdout impossible: {e}"))?;
    let stderr_file = File::create(&stderr_log).map_err(|e| format!("Log stderr impossible: {e}"))?;
    append_log(&stdout_log, &format!("Build dist Vite: {}\n", project_dir.display()))?;

    let mut command = Command::new(&npm);
    command
        .arg("run")
        .arg("build")
        .current_dir(&project_dir)
        .stdout(Stdio::from(stdout_file))
        .stderr(Stdio::from(stderr_file))
        .envs(build_env(&toolchain_dir));
    let mut child = hide_command_window(&mut command)
        .spawn()
        .map_err(|e| format!("Impossible de lancer npm run build: {e}"))?;

    let pid = child.id();
    let state_for_thread = Arc::clone(&state);
    let project_dir_string = project_dir.to_string_lossy().to_string();
    let stdout_string = stdout_log.to_string_lossy().to_string();
    let stderr_string = stderr_log.to_string_lossy().to_string();

    {
        let mut current = state.task.lock().map_err(|_| "Etat interne verrouille.".to_string())?;
        *current = TaskState {
            running: true,
            task: Some("Build dist Vite".to_string()),
            pid: Some(pid),
            exit_code: None,
            selected_dir: Some(project_dir_string),
            stdout_log: Some(stdout_string),
            stderr_log: Some(stderr_string),
            message: "Build dist lance.".to_string(),
        };
    }

    thread::spawn(move || {
        let exit = child.wait().ok().and_then(|s| s.code()).unwrap_or(-1);
        if let Ok(mut current) = state_for_thread.task.lock() {
            current.running = false;
            current.exit_code = Some(exit);
            current.message = if exit == 0 {
                "Build dist termine. Le dossier dist est pret.".to_string()
            } else {
                format!("Build dist termine avec le code npm {exit}.")
            };
        }
    });

    status(state)
}

#[tauri::command]
fn start_vite_watch(
    toolchain_dir: String,
    project_dir: String,
    state: tauri::State<'_, Arc<AppState>>,
) -> Result<TaskStateWithLogs, String> {
    let toolchain_dir = normalize_toolchain_root(&PathBuf::from(toolchain_dir.trim()));
    let project_dir = PathBuf::from(project_dir.trim());

    if toolchain_dir.as_os_str().is_empty() || project_dir.as_os_str().is_empty() {
        return Err("Choisis la toolchain et le projet Vite.".to_string());
    }
    if !project_dir.join("package.json").exists() {
        return Err("Le dossier choisi ne contient pas de package.json.".to_string());
    }

    {
        let current = state.task.lock().map_err(|_| "Etat interne verrouille.".to_string())?;
        if current.running {
            return Err("Une tache est deja en cours.".to_string());
        }
    }

    let logs_dir = app_log_dir()?;
    let stamp = timestamp()?;
    let stdout_log = logs_dir.join(format!("vite-watch-{stamp}.out.log"));
    let stderr_log = logs_dir.join(format!("vite-watch-{stamp}.err.log"));
    let stdout_file = File::create(&stdout_log).map_err(|e| format!("Log stdout impossible: {e}"))?;
    let stderr_file = File::create(&stderr_log).map_err(|e| format!("Log stderr impossible: {e}"))?;
    let npm = toolchain_dir.join("runtimes").join("nodejs").join("npm.cmd");

    let mut command = Command::new(&npm);
    command
        .arg("run")
        .arg("build:watch")
        .current_dir(&project_dir)
        .stdout(Stdio::from(stdout_file))
        .stderr(Stdio::from(stderr_file))
        .envs(build_env(&toolchain_dir));
    let mut child = hide_command_window(&mut command)
        .spawn()
        .map_err(|e| format!("Impossible de lancer npm run build:watch: {e}"))?;

    let pid = child.id();
    let state_for_thread = Arc::clone(&state);
    let stdout_string = stdout_log.to_string_lossy().to_string();
    let stderr_string = stderr_log.to_string_lossy().to_string();
    let project_dir_string = project_dir.to_string_lossy().to_string();

    {
        let mut current = state.task.lock().map_err(|_| "Etat interne verrouille.".to_string())?;
        *current = TaskState {
            running: true,
            task: Some("Vite build watch".to_string()),
            pid: Some(pid),
            exit_code: None,
            selected_dir: Some(project_dir_string),
            stdout_log: Some(stdout_string),
            stderr_log: Some(stderr_string),
            message: "Watch Vite lance. Le dossier dist sera reconstruit a chaque modification.".to_string(),
        };
    }

    thread::spawn(move || {
        let exit = child.wait().ok().and_then(|s| s.code()).unwrap_or(-1);
        if let Ok(mut current) = state_for_thread.task.lock() {
            current.running = false;
            current.exit_code = Some(exit);
            current.message = format!("Watch Vite arrete avec le code {exit}.");
        }
    });

    status(state)
}

#[tauri::command]
fn start_vite_dev(
    toolchain_dir: String,
    project_dir: String,
    state: tauri::State<'_, Arc<AppState>>,
) -> Result<TaskStateWithLogs, String> {
    start_vite_dev_server(toolchain_dir, project_dir, state)
}

#[tauri::command]
fn open_project_application(
    toolchain_dir: String,
    project_dir: String,
    state: tauri::State<'_, Arc<AppState>>,
) -> Result<TaskStateWithLogs, String> {
    let project_path = PathBuf::from(project_dir.trim());
    if project_path.as_os_str().is_empty() {
        return Err("Choisis une application a ouvrir.".to_string());
    }

    validate_vite_project(&project_path)?;

    let selected_dir = project_path.to_string_lossy().to_string();
    {
        let current = state.task.lock().map_err(|_| "Etat interne verrouille.".to_string())?;
        if current.running
            && current.task.as_deref() == Some("Vite localhost")
            && current.selected_dir.as_deref() == Some(selected_dir.as_str())
        {
            open_vite_dev_url()?;
            drop(current);
            return status(state);
        }
    }

    start_vite_dev_server(toolchain_dir, project_dir, state)
}

fn start_vite_dev_server(
    toolchain_dir: String,
    project_dir: String,
    state: tauri::State<'_, Arc<AppState>>,
) -> Result<TaskStateWithLogs, String> {
    let toolchain_dir = normalize_toolchain_root(&PathBuf::from(toolchain_dir.trim()));
    let project_dir = PathBuf::from(project_dir.trim());

    if toolchain_dir.as_os_str().is_empty() || project_dir.as_os_str().is_empty() {
        return Err("Choisis la toolchain et le projet Vite.".to_string());
    }
    validate_vite_project(&project_dir)?;
    let npm = toolchain_dir.join("runtimes").join("nodejs").join("npm.cmd");
    if !npm.exists() {
        return Err(format!("Node/npm portable introuvable: {}", npm.display()));
    }

    {
        let current = state.task.lock().map_err(|_| "Etat interne verrouille.".to_string())?;
        if current.running {
            return Err("Une tache est deja en cours.".to_string());
        }
    }

    let logs_dir = app_log_dir()?;
    let stamp = timestamp()?;
    let stdout_log = logs_dir.join(format!("vite-dev-{stamp}.out.log"));
    let stderr_log = logs_dir.join(format!("vite-dev-{stamp}.err.log"));
    let stdout_file = File::create(&stdout_log).map_err(|e| format!("Log stdout impossible: {e}"))?;
    let stderr_file = File::create(&stderr_log).map_err(|e| format!("Log stderr impossible: {e}"))?;
    append_log(&stdout_log, "Demarrage de Vite sur http://127.0.0.1:5173 ...\n")?;

    let mut command = Command::new(&npm);
    command
        .arg("run")
        .arg("dev")
        .arg("--")
        .arg("--host")
        .arg("127.0.0.1")
        .arg("--port")
        .arg("5173")
        .current_dir(&project_dir)
        .stdout(Stdio::from(stdout_file))
        .stderr(Stdio::from(stderr_file))
        .envs(build_env(&toolchain_dir));
    let mut child = hide_command_window(&mut command)
        .spawn()
        .map_err(|e| format!("Impossible de lancer npm run dev: {e}"))?;

    let pid = child.id();
    let state_for_thread = Arc::clone(&state);
    let stdout_string = stdout_log.to_string_lossy().to_string();
    let stderr_string = stderr_log.to_string_lossy().to_string();
    let project_dir_string = project_dir.to_string_lossy().to_string();

    {
        let mut current = state.task.lock().map_err(|_| "Etat interne verrouille.".to_string())?;
        *current = TaskState {
            running: true,
            task: Some("Vite localhost".to_string()),
            pid: Some(pid),
            exit_code: None,
            selected_dir: Some(project_dir_string),
            stdout_log: Some(stdout_string),
            stderr_log: Some(stderr_string),
            message: "Serveur Vite lance sur http://127.0.0.1:5173.".to_string(),
        };
    }

    thread::spawn(move || {
        for _ in 0..60 {
            if TcpStream::connect("127.0.0.1:5173").is_ok() {
                break;
            }
            thread::sleep(std::time::Duration::from_millis(250));
        }
        let _ = open_vite_dev_url();

        let exit = child.wait().ok().and_then(|s| s.code()).unwrap_or(-1);
        if let Ok(mut current) = state_for_thread.task.lock() {
            current.running = false;
            current.exit_code = Some(exit);
            current.message = format!("Serveur Vite arrete avec le code {exit}.");
        }
    });

    status(state)
}

#[tauri::command]
fn open_project_vscode(project_dir: String) -> Result<(), String> {
    let project_dir = PathBuf::from(project_dir.trim());
    if project_dir.as_os_str().is_empty() {
        return Err("Choisis un projet a ouvrir.".to_string());
    }
    let mut command = Command::new("cmd.exe");
    command.arg("/C").arg("code").arg(&project_dir);
    hide_command_window(&mut command)
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("Impossible d'ouvrir VS Code. Verifie que la commande code est installee: {e}"))
}

#[tauri::command]
fn launch_project_app(project_dir: String) -> Result<(), String> {
    let project_dir = PathBuf::from(project_dir.trim());
    if project_dir.as_os_str().is_empty() {
        return Err("Choisis une application a lancer.".to_string());
    }

    launch_project_index(&project_dir)
}

fn launch_project_index(project_dir: &Path) -> Result<(), String> {
    let index_path = if project_dir.join("package.json").exists() && project_dir.join("vite.config.ts").exists() {
        let dist_index = project_dir.join("dist").join("index.html");
        if !dist_index.exists() {
            return Err("Cette application Vite n'a pas encore de dist/index.html. Utilise Ouvrir application pour la lancer en localhost, ou build-la avant d'ouvrir dist.".to_string());
        }
        dist_index
    } else if project_dir.join("index.html").exists() {
        project_dir.join("index.html")
    } else if project_dir.join("dist").join("index.html").exists() {
        project_dir.join("dist").join("index.html")
    } else {
        return Err("Impossible de trouver index.html ou dist/index.html pour lancer l'application.".to_string());
    };

    let mut command = Command::new("cmd.exe");
    command.arg("/C").arg("start").arg("").arg(&index_path);
    hide_command_window(&mut command)
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("Impossible de lancer l'application locale: {e}"))
}

fn is_vite_project(project_dir: &Path) -> bool {
    project_dir.join("package.json").exists()
        && (project_dir.join("vite.config.ts").exists()
            || project_dir.join("vite.config.js").exists()
            || project_dir.join("vite.config.mjs").exists())
}

fn validate_vite_project(project_dir: &Path) -> Result<(), String> {
    if !project_dir.exists() {
        return Err(format!("Le dossier selectionne n'existe pas: {}", project_dir.display()));
    }
    if !project_dir.join("package.json").exists() {
        return Err("Le dossier selectionne n'est pas une application Vite: package.json introuvable.".to_string());
    }
    if !is_vite_project(project_dir) {
        return Err("Le dossier selectionne n'est pas une application Vite: vite.config.ts/js/mjs introuvable.".to_string());
    }

    let package_json = fs::read_to_string(project_dir.join("package.json"))
        .map_err(|e| format!("Impossible de lire package.json: {e}"))?;
    let parsed: serde_json::Value = serde_json::from_str(&package_json)
        .map_err(|e| format!("package.json invalide: {e}"))?;
    let has_dev_script = parsed
        .get("scripts")
        .and_then(|scripts| scripts.get("dev"))
        .and_then(|script| script.as_str())
        .map(|script| script.contains("vite"))
        .unwrap_or(false);
    if !has_dev_script {
        return Err("Le dossier selectionne n'est pas une application Vite lancable: script npm \"dev\" avec vite introuvable.".to_string());
    }

    Ok(())
}

fn open_url(url: &str) -> Result<(), String> {
    let mut command = Command::new("cmd.exe");
    command.arg("/C").arg("start").arg("").arg(url);
    hide_command_window(&mut command)
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("Impossible d'ouvrir le navigateur: {e}"))
}

fn open_vite_dev_url() -> Result<(), String> {
    let stamp = timestamp().unwrap_or(0);
    open_url(&format!("http://127.0.0.1:5173/?cache_bust={stamp}"))
}

#[tauri::command]
fn status(state: tauri::State<'_, Arc<AppState>>) -> Result<TaskStateWithLogs, String> {
    let current = state
        .task
        .lock()
        .map_err(|_| "Etat interne verrouille.".to_string())?
        .clone();
    Ok(TaskStateWithLogs {
        stdout_tail: current
            .stdout_log
            .as_ref()
            .map(|p| read_tail(Path::new(p), 500))
            .unwrap_or_default(),
        stderr_tail: current
            .stderr_log
            .as_ref()
            .map(|p| read_tail(Path::new(p), 500))
            .unwrap_or_default(),
        state: current,
    })
}

#[tauri::command]
fn stop_task(state: tauri::State<'_, Arc<AppState>>) -> Result<TaskStateWithLogs, String> {
    let pid = {
        let current = state.task.lock().map_err(|_| "Etat interne verrouille.".to_string())?;
        current.pid
    };

    if let Some(pid) = pid {
        let mut command = Command::new("taskkill");
        command.arg("/PID").arg(pid.to_string()).arg("/T").arg("/F");
        let _ = hide_command_window(&mut command).output();
    }

    if let Ok(mut current) = state.task.lock() {
        current.running = false;
        current.message = "Arret demande.".to_string();
    }

    status(state)
}

#[derive(Serialize)]
struct TaskStateWithLogs {
    state: TaskState,
    stdout_tail: String,
    stderr_tail: String,
}

struct RustBuildArgs {
    toolchain_dir: PathBuf,
    project_dir: PathBuf,
    output_dir: PathBuf,
    app_name: String,
    app_identifier: String,
    stdout_log: PathBuf,
    stderr_log: PathBuf,
}

struct RustBuildExeArgs {
    toolchain_dir: PathBuf,
    project_dir: PathBuf,
    output_dir: PathBuf,
    app_name: String,
    app_identifier: String,
    stdout_log: PathBuf,
    stderr_log: PathBuf,
}

struct RustInstallArgs {
    install_dir: PathBuf,
    stdout_log: PathBuf,
    stderr_log: PathBuf,
}

fn run_rust_install(args: RustInstallArgs) -> Result<(), String> {
    reset_log(&args.stdout_log)?;
    reset_log(&args.stderr_log)?;
    append_log(&args.stdout_log, "==> Installation toolchain lancee depuis Rust\n")?;
    let downloads = args.install_dir.join("downloads");
    let runtimes = args.install_dir.join("runtimes");
    fs::create_dir_all(&downloads).map_err(|e| format!("Impossible de creer downloads: {e}"))?;
    fs::create_dir_all(&runtimes).map_err(|e| format!("Impossible de creer runtimes: {e}"))?;

    let node_zip = downloads.join("node.zip");
    let jdk_zip = downloads.join("jdk17.zip");
    let rustup_init = downloads.join("rustup-init.exe");
    let cmdline_zip = downloads.join("commandlinetools.zip");

    download_file("https://nodejs.org/dist/v22.21.1/node-v22.21.1-win-x64.zip", &node_zip, &args.stdout_log, &args.stderr_log)?;
    download_file("https://api.adoptium.net/v3/binary/latest/17/ga/windows/x64/jdk/hotspot/normal/eclipse?project=jdk", &jdk_zip, &args.stdout_log, &args.stderr_log)?;
    download_file("https://win.rustup.rs/x86_64", &rustup_init, &args.stdout_log, &args.stderr_log)?;
    download_file("https://dl.google.com/android/repository/commandlinetools-win-13114758_latest.zip", &cmdline_zip, &args.stdout_log, &args.stderr_log)?;

    extract_single_root_zip(&node_zip, &runtimes.join("nodejs"), &args.stdout_log, &args.stderr_log)?;
    extract_single_root_zip(&jdk_zip, &runtimes.join("jdk-17"), &args.stdout_log, &args.stderr_log)?;
    extract_cmdline_tools(&cmdline_zip, &runtimes.join("android-sdk"), &args.stdout_log, &args.stderr_log)?;

    let cargo_home = runtimes.join("cargo");
    let rustup_home = runtimes.join("rustup");
    fs::create_dir_all(&cargo_home).map_err(|e| format!("Impossible de creer cargo home: {e}"))?;
    fs::create_dir_all(&rustup_home).map_err(|e| format!("Impossible de creer rustup home: {e}"))?;
    run_logged(
        Command::new(&rustup_init)
            .args(["-y", "--no-modify-path", "--default-toolchain", "stable"])
            .env("CARGO_HOME", &cargo_home)
            .env("RUSTUP_HOME", &rustup_home),
        &args.stdout_log,
        &args.stderr_log,
        "rustup-init",
    )?;
    let rustup = cargo_home.join("bin").join("rustup.exe");
    for target in [
        "aarch64-linux-android",
        "armv7-linux-androideabi",
        "i686-linux-android",
        "x86_64-linux-android",
    ] {
        run_logged(
            Command::new(&rustup)
                .args(["target", "add", target])
                .env("CARGO_HOME", &cargo_home)
                .env("RUSTUP_HOME", &rustup_home),
            &args.stdout_log,
            &args.stderr_log,
            &format!("rustup target add {target}"),
        )?;
    }

    let android_home = runtimes.join("android-sdk");
    let sdkmanager = android_home.join("cmdline-tools").join("latest").join("bin").join("sdkmanager.bat");
    let java_home = runtimes.join("jdk-17");
    let envs = build_env(&args.install_dir);
    run_logged_with_stdin(
        Command::new(&sdkmanager)
            .arg("--licenses")
            .envs(envs.clone())
            .env("JAVA_HOME", &java_home)
            .env("ANDROID_HOME", &android_home),
        "y\ny\ny\ny\ny\ny\ny\ny\ny\ny\n",
        &args.stdout_log,
        &args.stderr_log,
        "sdkmanager licenses",
    )?;
    run_logged(
        Command::new(&sdkmanager)
            .args([
                "--install",
                "platform-tools",
                "platforms;android-36",
                "build-tools;35.0.0",
                "ndk;27.0.12077973",
            ])
            .envs(envs),
        &args.stdout_log,
        &args.stderr_log,
        "sdkmanager install Android packages",
    )?;

    write_toolchain_helpers(&args.install_dir)?;
    append_log(&args.stdout_log, "\nInstallation terminee.\n")
}

fn build_vite_dist_if_needed(
    npm: &Path,
    project_dir: &Path,
    envs: &[(String, String)],
    stdout_log: &Path,
    stderr_log: &Path,
) -> Result<PathBuf, String> {
    validate_vite_project(project_dir)?;
    append_log(stdout_log, &format!("\n==> Build automatique du repertoire dist: {}\n", project_dir.display()))?;
    run_logged(
        Command::new(npm)
            .arg("install")
            .current_dir(project_dir)
            .envs(envs.iter().cloned()),
        stdout_log,
        stderr_log,
        "npm install application Vite",
    )?;
    run_logged(
        Command::new(npm)
            .args(["run", "build"])
            .current_dir(project_dir)
            .envs(envs.iter().cloned()),
        stdout_log,
        stderr_log,
        "npm run build application Vite",
    )?;
    let dist_dir = project_dir.join("dist");
    require_file(&dist_dir.join("index.html"), "dist/index.html")?;
    Ok(dist_dir)
}

fn run_rust_build(args: RustBuildArgs) -> Result<(), String> {
    reset_log(&args.stdout_log)?;
    reset_log(&args.stderr_log)?;
    append_log(&args.stdout_log, "==> Build Android lance depuis Rust\n")?;
    require_file(&args.toolchain_dir.join("runtimes").join("nodejs").join("npm.cmd"), "npm")?;
    require_file(&args.toolchain_dir.join("env.cmd"), "env.cmd")?;

    let envs = build_env(&args.toolchain_dir);
    let npm = args.toolchain_dir.join("runtimes").join("nodejs").join("npm.cmd");
    let mut project_dir = args.project_dir.clone();
    let is_tauri_project = project_dir.join("package.json").exists() && project_dir.join("src-tauri").exists();
    if !is_tauri_project && is_vite_project(&project_dir) {
        project_dir = build_vite_dist_if_needed(&npm, &project_dir, &envs, &args.stdout_log, &args.stderr_log)?;
    }
    if !is_tauri_project {
        require_file(&project_dir.join("index.html"), "index.html")?;
        project_dir = create_dist_wrapper(&args.toolchain_dir, &project_dir, &args.app_name, &args.app_identifier, &args.stdout_log)?;
    }
    ensure_default_icon(&project_dir.join("src-tauri"))?;

    fs::create_dir_all(&args.output_dir)
        .map_err(|e| format!("Impossible de creer {}: {e}", args.output_dir.display()))?;

    run_logged(
        Command::new(&npm).arg("install").current_dir(&project_dir).envs(envs.clone()),
        &args.stdout_log,
        &args.stderr_log,
        "npm install",
    )?;

    if !project_dir.join("src-tauri").join("gen").join("android").exists() {
        run_logged(
            Command::new(&npm).args(["run", "tauri", "android", "init"]).current_dir(&project_dir).envs(envs.clone()),
            &args.stdout_log,
            &args.stderr_log,
            "tauri android init",
        )?;
    }
    patch_android_release_minify(&project_dir.join("src-tauri").join("gen").join("android"), &args.stdout_log)?;

    let generated_wrapper = project_dir.join(".generated-dist-wrapper").exists();
    if generated_wrapper {
        append_log(&args.stdout_log, "\n==> Build direct sans symlink Tauri\n")?;
        let cargo = args.toolchain_dir.join("runtimes").join("cargo").join("bin").join("cargo.exe");
        require_file(&cargo, "cargo")?;
        run_logged_streaming(
            Command::new(&cargo)
                .args([
                    "build",
                    "--package",
                    "dist_tauri_android_wrapper",
                    "--target",
                    "aarch64-linux-android",
                    "--features",
                    "tauri/custom-protocol",
                    "--lib",
                    "--release",
                ])
                .arg("--manifest-path")
                .arg(project_dir.join("src-tauri").join("Cargo.toml"))
                .current_dir(project_dir.join("src-tauri"))
                .envs(envs.clone()),
            &args.stdout_log,
            &args.stderr_log,
            "cargo build Android arm64",
        )?;
        build_android_with_copied_lib(&args.toolchain_dir, &project_dir, &envs, &args.stdout_log, &args.stderr_log)?;
    } else {
        let build_result = run_logged(
            Command::new(&npm).args(["run", "tauri", "android", "build"]).current_dir(&project_dir).envs(envs.clone()),
            &args.stdout_log,
            &args.stderr_log,
            "npm run tauri android build",
        );

        if build_result.is_err() {
            append_log(&args.stdout_log, "\n==> Fallback Rust sans lien symbolique Windows\n")?;
            build_android_with_copied_lib(&args.toolchain_dir, &project_dir, &envs, &args.stdout_log, &args.stderr_log)?;
        }
    }

    copy_and_sign_artifacts(&args.toolchain_dir, &project_dir, &args.output_dir, &args.app_name, &args.stdout_log, &args.stderr_log)
}

fn run_rust_build_exe(args: RustBuildExeArgs) -> Result<(), String> {
    reset_log(&args.stdout_log)?;
    reset_log(&args.stderr_log)?;
    append_log(&args.stdout_log, "==> Build EXE lance depuis Rust\n")?;
    require_file(&args.toolchain_dir.join("runtimes").join("nodejs").join("npm.cmd"), "npm")?;
    require_file(&args.toolchain_dir.join("env.cmd"), "env.cmd")?;

    let envs = build_env(&args.toolchain_dir);
    let npm = args.toolchain_dir.join("runtimes").join("nodejs").join("npm.cmd");
    let mut project_dir = args.project_dir.clone();
    let is_tauri_project = project_dir.join("package.json").exists() && project_dir.join("src-tauri").exists();
    if !is_tauri_project && is_vite_project(&project_dir) {
        project_dir = build_vite_dist_if_needed(&npm, &project_dir, &envs, &args.stdout_log, &args.stderr_log)?;
    }
    if !is_tauri_project {
        require_file(&project_dir.join("index.html"), "index.html")?;
        project_dir = create_dist_wrapper(&args.toolchain_dir, &project_dir, &args.app_name, &args.app_identifier, &args.stdout_log)?;
    }
    ensure_default_icon(&project_dir.join("src-tauri"))?;

    fs::create_dir_all(&args.output_dir)
        .map_err(|e| format!("Impossible de creer {}: {e}", args.output_dir.display()))?;

    run_logged(
        Command::new(&npm).arg("install").current_dir(&project_dir).envs(envs.clone()),
        &args.stdout_log,
        &args.stderr_log,
        "npm install",
    )?;

    let tauri_cmd = project_dir
        .join("node_modules")
        .join(".bin")
        .join(if cfg!(windows) { "tauri.cmd" } else { "tauri" });
    if tauri_cmd.exists() {
        run_logged_streaming(
            Command::new(&tauri_cmd)
                .arg("build")
                .current_dir(&project_dir)
                .envs(envs.clone()),
            &args.stdout_log,
            &args.stderr_log,
            "tauri build EXE",
        )?;
    } else {
        run_logged_streaming(
            Command::new(&npm)
                .args(["run", "tauri", "build"])
                .current_dir(&project_dir)
                .envs(envs.clone()),
            &args.stdout_log,
            &args.stderr_log,
            "npm run tauri build",
        )?;
    }

    copy_desktop_artifacts(&project_dir, &args.output_dir, &args.app_name, &args.stdout_log)
}

fn build_android_with_copied_lib(
    toolchain_dir: &Path,
    project_dir: &Path,
    envs: &[(String, String)],
    stdout_log: &Path,
    stderr_log: &Path,
) -> Result<(), String> {
    let so_dir = project_dir
        .join("src-tauri")
        .join("target")
        .join("aarch64-linux-android")
        .join("release");
    let gradle_dir = project_dir.join("src-tauri").join("gen").join("android");
    let gradlew = gradle_dir.join("gradlew.bat");
    patch_android_release_minify(&gradle_dir, stdout_log)?;
    ensure_tauri_settings_gradle(toolchain_dir, &gradle_dir, stdout_log)?;
    ensure_tauri_app_build_gradle(&gradle_dir, stdout_log)?;
    ensure_android_generated_sources(toolchain_dir, &gradle_dir, stdout_log)?;
    let so_files = list_files(&so_dir)?
        .into_iter()
        .filter(|path| {
            path.extension()
                .and_then(|ext| ext.to_str())
                .map(|ext| ext.eq_ignore_ascii_case("so"))
                .unwrap_or(false)
        })
        .collect::<Vec<_>>();
    if so_files.is_empty() {
        return Err(format!("Aucune librairie Android arm64 trouvee dans {}", so_dir.display()));
    }
    require_file(&gradlew, "gradlew.bat")?;
    let jni_dir = gradle_dir
        .join("app")
        .join("src")
        .join("main")
        .join("jniLibs")
        .join("arm64-v8a");
    fs::create_dir_all(&jni_dir).map_err(|e| format!("Impossible de creer jniLibs: {e}"))?;
    for so_source in so_files {
        let file_name = so_source
            .file_name()
            .ok_or_else(|| format!("Nom de librairie invalide: {}", so_source.display()))?;
        let copied_to = jni_dir.join(file_name);
        fs::copy(&so_source, &copied_to)
            .map_err(|e| format!("Impossible de copier la librairie native {}: {e}", so_source.display()))?;
        append_log(stdout_log, &format!("Lib native copiee: {}\n", copied_to.display()))?;
    }
    let gradle_arm64 = run_logged_streaming(
        Command::new(&gradlew)
            .args([
                "--no-daemon",
                "--console",
                "plain",
                "--stacktrace",
                "--info",
                ":app:assembleArm64Release",
                "-x",
                "rustBuildArm64Release",
            ])
            .current_dir(&gradle_dir)
            .envs(envs.iter().cloned()),
        stdout_log,
        stderr_log,
        "gradle assembleArm64Release",
    );
    if gradle_arm64.is_err() {
        append_log(stdout_log, "\n==> Fallback Gradle assembleRelease\n")?;
        run_logged_streaming(
            Command::new(&gradlew)
                .args([
                    "--no-daemon",
                    "--console",
                    "plain",
                    "--stacktrace",
                    "--info",
                    ":app:assembleRelease",
                    "-x",
                    "rustBuildArm64Release",
                ])
                .current_dir(&gradle_dir)
                .envs(envs.iter().cloned()),
            stdout_log,
            stderr_log,
            "gradle assembleRelease",
        )?;
    }
    Ok(())
}

fn build_env(toolchain_dir: &Path) -> Vec<(String, String)> {
    let java_home = toolchain_dir.join("runtimes").join("jdk-17");
    let android_home = toolchain_dir.join("runtimes").join("android-sdk");
    let cargo_home = toolchain_dir.join("runtimes").join("cargo");
    let rustup_home = toolchain_dir.join("runtimes").join("rustup");
    let node_dir = toolchain_dir.join("runtimes").join("nodejs");
    let ndk_bin = android_home
        .join("ndk")
        .join("27.0.12077973")
        .join("toolchains")
        .join("llvm")
        .join("prebuilt")
        .join("windows-x86_64")
        .join("bin");
    let existing_path = std::env::var("PATH").unwrap_or_default();
    let path = [
        node_dir,
        java_home.join("bin"),
        cargo_home.join("bin"),
        android_home.join("platform-tools"),
        android_home.join("cmdline-tools").join("latest").join("bin"),
        ndk_bin.clone(),
    ]
    .into_iter()
    .map(|p| p.to_string_lossy().to_string())
    .chain(std::iter::once(existing_path))
    .collect::<Vec<_>>()
    .join(";");
    let android_linker = ndk_bin.join("aarch64-linux-android24-clang.cmd");
    let android_cxx = ndk_bin.join("aarch64-linux-android24-clang++.cmd");
    let android_ar = ndk_bin.join("llvm-ar.exe");
    vec![
        ("TOOLCHAIN_ROOT".to_string(), toolchain_dir.to_string_lossy().to_string()),
        ("JAVA_HOME".to_string(), java_home.to_string_lossy().to_string()),
        ("ANDROID_HOME".to_string(), android_home.to_string_lossy().to_string()),
        ("ANDROID_SDK_ROOT".to_string(), android_home.to_string_lossy().to_string()),
        ("CARGO_HOME".to_string(), cargo_home.to_string_lossy().to_string()),
        ("RUSTUP_HOME".to_string(), rustup_home.to_string_lossy().to_string()),
        (
            "CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER".to_string(),
            android_linker.to_string_lossy().to_string(),
        ),
        ("CC_aarch64_linux_android".to_string(), android_linker.to_string_lossy().to_string()),
        ("CXX_aarch64_linux_android".to_string(), android_cxx.to_string_lossy().to_string()),
        ("AR_aarch64_linux_android".to_string(), android_ar.to_string_lossy().to_string()),
        ("PATH".to_string(), path),
    ]
}

fn hide_command_window(command: &mut Command) -> &mut Command {
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x08000000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command
}

fn run_logged(command: &mut Command, stdout_log: &Path, stderr_log: &Path, label: &str) -> Result<(), String> {
    append_log(stdout_log, &format!("\n==> {label}\n"))?;
    append_log(stdout_log, &format!("Commande: {:?}\n", command))?;
    hide_command_window(command);
    let output = command
        .output()
        .map_err(|e| {
            let message = format!("Impossible de lancer {label}: {e}");
            let _ = append_log(stderr_log, &format!("{message}\n"));
            message
        })?;
    append_log(stdout_log, &String::from_utf8_lossy(&output.stdout))?;
    append_log(stderr_log, &String::from_utf8_lossy(&output.stderr))?;
    if output.status.success() {
        Ok(())
    } else {
        let message = format!("{label} a echoue avec le code {:?}", output.status.code());
        append_log(stderr_log, &format!("{message}\n"))?;
        Err(message)
    }
}

fn run_logged_streaming(command: &mut Command, stdout_log: &Path, stderr_log: &Path, label: &str) -> Result<(), String> {
    append_log(stdout_log, &format!("\n==> {label}\n"))?;
    append_log(stdout_log, &format!("Commande: {:?}\n", command))?;
    append_log(stdout_log, "Sortie en direct active, cette etape peut prendre plusieurs minutes.\n")?;
    let stdout_file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(stdout_log)
        .map_err(|e| format!("Impossible d'ouvrir {}: {e}", stdout_log.display()))?;
    let stderr_file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(stderr_log)
        .map_err(|e| format!("Impossible d'ouvrir {}: {e}", stderr_log.display()))?;
    hide_command_window(command);
    let status = command
        .stdout(Stdio::from(stdout_file))
        .stderr(Stdio::from(stderr_file))
        .status()
        .map_err(|e| {
            let message = format!("Impossible de lancer {label}: {e}");
            let _ = append_log(stderr_log, &format!("{message}\n"));
            message
        })?;
    append_log(stdout_log, &format!("\nCode retour {label}: {:?}\n", status.code()))?;
    if status.success() {
        Ok(())
    } else {
        let message = format!("{label} a echoue avec le code {:?}", status.code());
        append_log(stderr_log, &format!("{message}\n"))?;
        Err(message)
    }
}

fn run_logged_with_stdin(
    command: &mut Command,
    stdin_text: &str,
    stdout_log: &Path,
    stderr_log: &Path,
    label: &str,
) -> Result<(), String> {
    append_log(stdout_log, &format!("\n==> {label}\n"))?;
    append_log(stdout_log, &format!("Commande: {:?}\n", command))?;
    hide_command_window(command);
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| {
            let message = format!("Impossible de lancer {label}: {e}");
            let _ = append_log(stderr_log, &format!("{message}\n"));
            message
        })?;
    if let Some(stdin) = child.stdin.as_mut() {
        stdin
            .write_all(stdin_text.as_bytes())
            .map_err(|e| format!("Impossible d'ecrire stdin pour {label}: {e}"))?;
    }
    let output = child
        .wait_with_output()
        .map_err(|e| format!("Impossible d'attendre {label}: {e}"))?;
    append_log(stdout_log, &String::from_utf8_lossy(&output.stdout))?;
    append_log(stderr_log, &String::from_utf8_lossy(&output.stderr))?;
    if output.status.success() {
        Ok(())
    } else {
        let message = format!("{label} a echoue avec le code {:?}", output.status.code());
        append_log(stderr_log, &format!("{message}\n"))?;
        Err(message)
    }
}

fn patch_android_release_minify(gradle_dir: &Path, stdout_log: &Path) -> Result<(), String> {
    let build_gradle = gradle_dir.join("app").join("build.gradle.kts");
    if !build_gradle.exists() {
        return Ok(());
    }
    let original = fs::read_to_string(&build_gradle)
        .map_err(|e| format!("Impossible de lire {}: {e}", build_gradle.display()))?;
    let patched = original
        .replace("isMinifyEnabled = true", "isMinifyEnabled = false")
        .replace("isShrinkResources = true", "isShrinkResources = false")
        .replace(
            "versionCode = tauriProperties.getProperty(\"tauri.android.versionCode\", \"1\").toInt()",
            "versionCode = tauriProperties.getProperty(\"tauri.android.versionCode\", \"2000000\").toInt()",
        );
    if patched != original {
        fs::write(&build_gradle, patched)
            .map_err(|e| format!("Impossible d'ecrire {}: {e}", build_gradle.display()))?;
        append_log(
            stdout_log,
            &format!("Patch Android release: R8/minify desactive et versionCode ajuste dans {}\n", build_gradle.display()),
        )?;
    }
    Ok(())
}

fn ensure_tauri_settings_gradle(
    toolchain_dir: &Path,
    gradle_dir: &Path,
    stdout_log: &Path,
) -> Result<(), String> {
    let tauri_android_dir = find_tauri_android_dir(toolchain_dir)?;
    let settings_path = gradle_dir.join("tauri.settings.gradle");
    let escaped = tauri_android_dir.to_string_lossy().replace('\\', "/");
    let text = format!(
        "// THIS IS AN AUTOGENERATED FILE. DO NOT EDIT THIS FILE DIRECTLY.\ninclude ':tauri-android'\nproject(':tauri-android').projectDir = new File(\"{escaped}\")\n"
    );
    write_utf8(&settings_path, &text)?;
    append_log(
        stdout_log,
        &format!("Tauri Android settings genere: {}\n", settings_path.display()),
    )
}

fn ensure_tauri_app_build_gradle(gradle_dir: &Path, stdout_log: &Path) -> Result<(), String> {
    let app_gradle = gradle_dir.join("app").join("tauri.build.gradle.kts");
    let text = "// THIS IS AN AUTOGENERATED FILE. DO NOT EDIT THIS FILE DIRECTLY.\nval implementation by configurations\ndependencies {\n  implementation(\"androidx.lifecycle:lifecycle-process:2.10.0\")\n  implementation(project(\":tauri-android\"))\n}\n";
    write_utf8(&app_gradle, text)?;
    append_log(
        stdout_log,
        &format!("Tauri Android app build genere: {}\n", app_gradle.display()),
    )
}

fn ensure_android_generated_sources(
    toolchain_dir: &Path,
    gradle_dir: &Path,
    stdout_log: &Path,
) -> Result<(), String> {
    let package_name = read_android_package_name(gradle_dir)?;
    let tauri_android_dir = find_tauri_android_dir(toolchain_dir)?;
    let wry_kotlin_dir = find_wry_kotlin_dir(toolchain_dir)?;
    let package_dir = package_name.replace('.', "\\");
    let generated_dir = gradle_dir
        .join("app")
        .join("src")
        .join("main")
        .join("java")
        .join(package_dir);
    fs::create_dir_all(&generated_dir)
        .map_err(|e| format!("Impossible de creer {}: {e}", generated_dir.display()))?;
    let old_generated_dir = generated_dir.join("generated");
    if old_generated_dir.exists() {
        fs::remove_dir_all(&old_generated_dir)
            .map_err(|e| format!("Impossible de nettoyer {}: {e}", old_generated_dir.display()))?;
    }

    let tauri_activity_template = tauri_android_dir
        .parent()
        .ok_or_else(|| format!("Chemin Tauri Android invalide: {}", tauri_android_dir.display()))?
        .join("android-codegen")
        .join("TauriActivity.kt");
    copy_android_template(&tauri_activity_template, &generated_dir, &package_name, "dist_tauri_android_wrapper_lib")?;
    for name in [
        "Ipc.kt",
        "Logger.kt",
        "PermissionHelper.kt",
        "Rust.kt",
        "RustWebChromeClient.kt",
        "RustWebView.kt",
        "RustWebViewClient.kt",
        "WryActivity.kt",
        "proguard-wry.pro",
    ] {
        copy_android_template(&wry_kotlin_dir.join(name), &generated_dir, &package_name, "dist_tauri_android_wrapper_lib")?;
    }
    append_log(
        stdout_log,
        &format!("Sources Android Tauri/Wry generees dans {}\n", generated_dir.display()),
    )
}

fn copy_android_template(template: &Path, generated_dir: &Path, package_name: &str, library_name: &str) -> Result<(), String> {
    require_file(template, "template Android")?;
    let target = generated_dir.join(
        template
            .file_name()
            .ok_or_else(|| format!("Nom de template invalide: {}", template.display()))?,
    );
    let bytes = fs::read(template)
        .map_err(|e| format!("Impossible de lire {}: {e}", template.display()))?;
    let bytes = match String::from_utf8(bytes) {
        Ok(text) => text
            .replace("{{package}}", package_name)
            .replace("{{package-unescaped}}", package_name)
            .replace("{{library}}", library_name)
            .replace("{{class-init}}", "")
            .replace("{{class-extension}}", "")
            .into_bytes(),
        Err(error) => error.into_bytes(),
    };
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("Impossible de creer {}: {e}", parent.display()))?;
    }
    fs::write(&target, bytes)
        .map_err(|e| format!("Impossible d'ecrire {}: {e}", target.display()))
}

fn read_android_package_name(gradle_dir: &Path) -> Result<String, String> {
    let build_gradle = gradle_dir.join("app").join("build.gradle.kts");
    let text = fs::read_to_string(&build_gradle)
        .map_err(|e| format!("Impossible de lire {}: {e}", build_gradle.display()))?;
    for key in ["namespace", "applicationId"] {
        if let Some(value) = read_quoted_gradle_value(&text, key) {
            return Ok(value);
        }
    }
    Err(format!("Package Android introuvable dans {}", build_gradle.display()))
}

fn read_quoted_gradle_value(text: &str, key: &str) -> Option<String> {
    for line in text.lines() {
        let trimmed = line.trim();
        if !trimmed.starts_with(key) {
            continue;
        }
        let (_, rhs) = trimmed.split_once('=')?;
        let value = rhs.trim().trim_matches('"').trim_matches('\'').to_string();
        if !value.is_empty() {
            return Some(value);
        }
    }
    None
}

fn find_tauri_android_dir(toolchain_dir: &Path) -> Result<PathBuf, String> {
    let registry_src = toolchain_dir
        .join("runtimes")
        .join("cargo")
        .join("registry")
        .join("src");
    if !registry_src.exists() {
        return Err(format!("Registry Cargo introuvable: {}", registry_src.display()));
    }
    for registry in fs::read_dir(&registry_src)
        .map_err(|e| format!("Impossible de lire {}: {e}", registry_src.display()))?
    {
        let registry = registry.map_err(|e| e.to_string())?.path();
        if !registry.is_dir() {
            continue;
        }
        let exact = registry.join("tauri-2.11.1").join("mobile").join("android");
        if exact.exists() {
            return Ok(exact);
        }
        for entry in fs::read_dir(&registry).map_err(|e| format!("Impossible de lire {}: {e}", registry.display()))? {
            let path = entry.map_err(|e| e.to_string())?.path();
            let is_tauri = path
                .file_name()
                .and_then(|name| name.to_str())
                .map(|name| name.starts_with("tauri-"))
                .unwrap_or(false);
            let android_dir = path.join("mobile").join("android");
            if is_tauri && android_dir.exists() {
                return Ok(android_dir);
            }
        }
    }
    Err(format!("Module Android Tauri introuvable dans {}", registry_src.display()))
}

fn find_wry_kotlin_dir(toolchain_dir: &Path) -> Result<PathBuf, String> {
    let registry_src = toolchain_dir
        .join("runtimes")
        .join("cargo")
        .join("registry")
        .join("src");
    for registry in fs::read_dir(&registry_src)
        .map_err(|e| format!("Impossible de lire {}: {e}", registry_src.display()))?
    {
        let registry = registry.map_err(|e| e.to_string())?.path();
        if !registry.is_dir() {
            continue;
        }
        for entry in fs::read_dir(&registry).map_err(|e| format!("Impossible de lire {}: {e}", registry.display()))? {
            let path = entry.map_err(|e| e.to_string())?.path();
            let is_wry = path
                .file_name()
                .and_then(|name| name.to_str())
                .map(|name| name.starts_with("wry-"))
                .unwrap_or(false);
            let kotlin_dir = path.join("src").join("android").join("kotlin");
            if is_wry && kotlin_dir.exists() {
                return Ok(kotlin_dir);
            }
        }
    }
    Err(format!("Templates Android Wry introuvables dans {}", registry_src.display()))
}

fn download_file(url: &str, destination: &Path, stdout_log: &Path, stderr_log: &Path) -> Result<(), String> {
    if destination.exists() {
        append_log(stdout_log, &format!("Deja telecharge: {}\n", destination.display()))?;
        return Ok(());
    }
    if let Some(parent) = destination.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("Impossible de creer {}: {e}", parent.display()))?;
    }
    run_logged(
        Command::new(curl_exe())
            .args(["-L", "--fail", "--retry", "3", "-o"])
            .arg(destination)
            .arg(url),
        stdout_log,
        stderr_log,
        &format!("download {url}"),
    )
}

fn extract_single_root_zip(zip: &Path, destination: &Path, stdout_log: &Path, stderr_log: &Path) -> Result<(), String> {
    if destination.exists() {
        append_log(stdout_log, &format!("Deja extrait: {}\n", destination.display()))?;
        return Ok(());
    }
    let temp = destination.with_extension("extracting");
    if temp.exists() {
        fs::remove_dir_all(&temp).map_err(|e| format!("Impossible de nettoyer {}: {e}", temp.display()))?;
    }
    fs::create_dir_all(&temp).map_err(|e| format!("Impossible de creer {}: {e}", temp.display()))?;
    run_logged(
        Command::new(tar_exe()).args(["-xf"]).arg(zip).arg("-C").arg(&temp),
        stdout_log,
        stderr_log,
        &format!("extract {}", zip.display()),
    )?;
    let roots = fs::read_dir(&temp)
        .map_err(|e| format!("Impossible de lire {}: {e}", temp.display()))?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .collect::<Vec<_>>();
    let root = roots
        .iter()
        .find(|path| path.is_dir())
        .ok_or_else(|| format!("Archive sans dossier racine: {}", zip.display()))?;
    if let Some(parent) = destination.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("Impossible de creer {}: {e}", parent.display()))?;
    }
    fs::rename(root, destination).or_else(|_| {
        copy_dir_recursive(root, destination)?;
        fs::remove_dir_all(root).map_err(|e| format!("Impossible de nettoyer extraction: {e}"))
    })?;
    let _ = fs::remove_dir_all(temp);
    Ok(())
}

fn extract_cmdline_tools(zip: &Path, android_sdk: &Path, stdout_log: &Path, stderr_log: &Path) -> Result<(), String> {
    let latest = android_sdk.join("cmdline-tools").join("latest");
    if latest.join("bin").join("sdkmanager.bat").exists() {
        append_log(stdout_log, &format!("Deja extrait: {}\n", latest.display()))?;
        return Ok(());
    }
    let temp = android_sdk.join(".cmdline-tools-extracting");
    if temp.exists() {
        fs::remove_dir_all(&temp).map_err(|e| format!("Impossible de nettoyer {}: {e}", temp.display()))?;
    }
    fs::create_dir_all(&temp).map_err(|e| format!("Impossible de creer {}: {e}", temp.display()))?;
    run_logged(
        Command::new(tar_exe()).args(["-xf"]).arg(zip).arg("-C").arg(&temp),
        stdout_log,
        stderr_log,
        "extract Android command line tools",
    )?;
    let extracted = temp.join("cmdline-tools");
    fs::create_dir_all(latest.parent().unwrap()).map_err(|e| format!("Impossible de creer cmdline-tools: {e}"))?;
    if latest.exists() {
        fs::remove_dir_all(&latest).map_err(|e| format!("Impossible de nettoyer latest: {e}"))?;
    }
    fs::rename(&extracted, &latest).or_else(|_| {
        copy_dir_recursive(&extracted, &latest)?;
        fs::remove_dir_all(&extracted).map_err(|e| format!("Impossible de nettoyer cmdline extraction: {e}"))
    })?;
    let _ = fs::remove_dir_all(temp);
    Ok(())
}

fn write_toolchain_helpers(install_dir: &Path) -> Result<(), String> {
    write_utf8(
        &install_dir.join("env.cmd"),
        r#"@echo off
set "TOOLCHAIN_ROOT=%~dp0"
set "JAVA_HOME=%TOOLCHAIN_ROOT%runtimes\jdk-17"
set "ANDROID_HOME=%TOOLCHAIN_ROOT%runtimes\android-sdk"
set "ANDROID_SDK_ROOT=%ANDROID_HOME%"
set "CARGO_HOME=%TOOLCHAIN_ROOT%runtimes\cargo"
set "RUSTUP_HOME=%TOOLCHAIN_ROOT%runtimes\rustup"
set "PATH=%TOOLCHAIN_ROOT%runtimes\nodejs;%JAVA_HOME%\bin;%CARGO_HOME%\bin;%ANDROID_HOME%\platform-tools;%ANDROID_HOME%\cmdline-tools\latest\bin;%PATH%"
"#,
    )?;
    write_utf8(
        &install_dir.join("README_TOOLCHAIN.txt"),
        "Toolchain Tauri Android installee par Tauri Android Toolchain Manager.\r\nLes commandes principales sont lancees par l'application Rust.\r\n",
    )
}

fn curl_exe() -> PathBuf {
    std::env::var_os("SystemRoot")
        .map(PathBuf::from)
        .map(|root| root.join("System32").join("curl.exe"))
        .filter(|path| path.exists())
        .unwrap_or_else(|| PathBuf::from("curl.exe"))
}

fn tar_exe() -> PathBuf {
    std::env::var_os("SystemRoot")
        .map(PathBuf::from)
        .map(|root| root.join("System32").join("tar.exe"))
        .filter(|path| path.exists())
        .unwrap_or_else(|| PathBuf::from("tar.exe"))
}

fn reset_log(path: &Path) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("Impossible de creer {}: {e}", parent.display()))?;
    }
    File::create(path).map(|_| ()).map_err(|e| format!("Impossible de creer {}: {e}", path.display()))
}

fn append_log(path: &Path, text: &str) -> Result<(), String> {
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|e| format!("Impossible d'ecrire {}: {e}", path.display()))?;
    file.write_all(text.as_bytes())
        .map_err(|e| format!("Impossible d'ecrire {}: {e}", path.display()))
}

fn require_file(path: &Path, label: &str) -> Result<(), String> {
    if path.exists() {
        Ok(())
    } else {
        Err(format!("{label} introuvable: {}", path.display()))
    }
}

fn create_dist_wrapper(
    toolchain_dir: &Path,
    source_dir: &Path,
    app_name: &str,
    app_identifier: &str,
    stdout_log: &Path,
) -> Result<PathBuf, String> {
    append_log(stdout_log, "\n==> Creation du wrapper Tauri temporaire\n")?;
    let wrapper_dir = toolchain_dir
        .join("build-workspaces")
        .join(format!("dist-wrapper-{}", stable_path_hash(source_dir)));
    if wrapper_dir.exists() {
        fs::remove_dir_all(&wrapper_dir)
            .map_err(|e| format!("Impossible de supprimer {}: {e}", wrapper_dir.display()))?;
    }
    let dist_dir = wrapper_dir.join("dist");
    let src_tauri_dir = wrapper_dir.join("src-tauri");
    fs::create_dir_all(src_tauri_dir.join("src")).map_err(|e| format!("Impossible de creer wrapper: {e}"))?;
    copy_dist(source_dir, &dist_dir)?;
    ensure_default_icon(&src_tauri_dir)?;
    write_utf8(&wrapper_dir.join(".generated-dist-wrapper"), "1")?;
    let package_name = sanitize_project_name(app_identifier);
    write_utf8(
        &wrapper_dir.join("package.json"),
        &format!(
            r#"{{
  "name": "{}",
  "version": "1.0.0",
  "private": true,
  "type": "module",
  "scripts": {{
    "tauri": "tauri"
  }},
  "devDependencies": {{
    "@tauri-apps/cli": "^2.11.1"
  }}
}}
"#,
            if package_name.is_empty() { "dist-tauri-android-wrapper" } else { &package_name }
        ),
    )?;
    write_utf8(
        &src_tauri_dir.join("Cargo.toml"),
        r#"[package]
name = "dist_tauri_android_wrapper"
version = "1.0.0"
description = "Generated dist wrapper"
authors = ["Tauri Android Toolchain Manager"]
edition = "2021"

[build-dependencies]
tauri-build = { version = "2", features = [] }

[dependencies]
tauri = { version = "2", features = [] }

[lib]
name = "dist_tauri_android_wrapper_lib"
crate-type = ["staticlib", "cdylib", "rlib"]

[profile.release]
panic = "abort"
codegen-units = 1
lto = true
opt-level = "s"
strip = true
"#,
    )?;
    write_utf8(&src_tauri_dir.join("build.rs"), "fn main() { tauri_build::build() }\n")?;
    write_utf8(
        &src_tauri_dir.join("src").join("main.rs"),
        "#![cfg_attr(not(debug_assertions), windows_subsystem = \"windows\")]\n\nfn main() { dist_tauri_android_wrapper_lib::run(); }\n",
    )?;
    write_utf8(
        &src_tauri_dir.join("src").join("lib.rs"),
        r#"#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
"#,
    )?;
    let conf = serde_json::json!({
        "$schema": "https://schema.tauri.app/config/2",
        "productName": app_name,
        "version": "1.0.0",
        "identifier": app_identifier,
        "build": { "frontendDist": "../dist" },
        "app": {
            "windows": [{
                "title": app_name,
                "width": 960,
                "height": 640,
                "resizable": true
            }],
            "security": { "csp": null }
        },
        "bundle": {
            "active": false,
            "icon": ["icons/icon.png"]
        }
    });
    write_utf8(
        &src_tauri_dir.join("tauri.conf.json"),
        &serde_json::to_string_pretty(&conf).map_err(|e| e.to_string())?,
    )?;
    Ok(wrapper_dir)
}

fn ensure_default_icon(src_tauri_dir: &Path) -> Result<(), String> {
    let icon_path = src_tauri_dir.join("icons").join("icon.png");
    if let Some(parent) = icon_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("Impossible de creer {}: {e}", parent.display()))?;
    }
    if !icon_path.exists() {
        write_default_icon_png(&icon_path)?;
    }
    let ico_path = src_tauri_dir.join("icons").join("icon.ico");
    if !ico_path.exists() {
        write_default_icon_ico(&icon_path, &ico_path)?;
    }
    Ok(())
}

fn write_default_icon_png(path: &Path) -> Result<(), String> {
    let file = File::create(path)
        .map_err(|e| format!("Impossible de creer {}: {e}", path.display()))?;
    let mut encoder = png::Encoder::new(file, 512, 512);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder
        .write_header()
        .map_err(|e| format!("Impossible d'ecrire l'entete PNG {}: {e}", path.display()))?;
    let mut pixels = vec![0u8; 512 * 512 * 4];
    for y in 0..512usize {
        for x in 0..512usize {
            let dx = x as i32 - 256;
            let dy = y as i32 - 256;
            let dist = dx * dx + dy * dy;
            let offset = (y * 512 + x) * 4;
            let (r, g, b) = if dist < 190 * 190 {
                if x < 186 {
                    (70, 181, 173)
                } else if y > 315 {
                    (255, 197, 77)
                } else {
                    (38, 109, 210)
                }
            } else {
                (19, 24, 31)
            };
            pixels[offset] = r;
            pixels[offset + 1] = g;
            pixels[offset + 2] = b;
            pixels[offset + 3] = 255;
        }
    }
    writer
        .write_image_data(&pixels)
        .map_err(|e| format!("Impossible d'ecrire le PNG {}: {e}", path.display()))
}

fn write_default_icon_ico(png_path: &Path, ico_path: &Path) -> Result<(), String> {
    let png_bytes = fs::read(png_path)
        .map_err(|e| format!("Impossible de lire le PNG {}: {e}", png_path.display()))?;
    let mut ico = Vec::with_capacity(22 + png_bytes.len());
    ico.extend_from_slice(&0u16.to_le_bytes());
    ico.extend_from_slice(&1u16.to_le_bytes());
    ico.extend_from_slice(&1u16.to_le_bytes());
    ico.push(0);
    ico.push(0);
    ico.push(0);
    ico.push(0);
    ico.extend_from_slice(&1u16.to_le_bytes());
    ico.extend_from_slice(&32u16.to_le_bytes());
    ico.extend_from_slice(&(png_bytes.len() as u32).to_le_bytes());
    ico.extend_from_slice(&22u32.to_le_bytes());
    ico.extend_from_slice(&png_bytes);
    fs::write(ico_path, ico)
        .map_err(|e| format!("Impossible d'ecrire ICO {}: {e}", ico_path.display()))
}

fn copy_dist(source: &Path, destination: &Path) -> Result<(), String> {
    if destination.exists() {
        fs::remove_dir_all(destination)
            .map_err(|e| format!("Impossible de supprimer {}: {e}", destination.display()))?;
    }
    copy_dir_recursive(source, destination)?;
    patch_web_paths(destination)
}

fn copy_dir_recursive(source: &Path, destination: &Path) -> Result<(), String> {
    fs::create_dir_all(destination)
        .map_err(|e| format!("Impossible de creer {}: {e}", destination.display()))?;
    for entry in fs::read_dir(source).map_err(|e| format!("Impossible de lire {}: {e}", source.display()))? {
        let entry = entry.map_err(|e| e.to_string())?;
        let source_path = entry.path();
        let dest_path = destination.join(entry.file_name());
        if source_path.is_dir() {
            copy_dir_recursive(&source_path, &dest_path)?;
        } else {
            fs::copy(&source_path, &dest_path)
                .map_err(|e| format!("Impossible de copier {}: {e}", source_path.display()))?;
        }
    }
    Ok(())
}

fn patch_web_paths(root: &Path) -> Result<(), String> {
    for file in list_files(root)? {
        let ext = file.extension().and_then(|e| e.to_str()).unwrap_or_default();
        if !matches!(ext, "html" | "js" | "css") {
            continue;
        }
        let mut text = fs::read_to_string(&file).map_err(|e| format!("Impossible de lire {}: {e}", file.display()))?;
        text = text
            .replace("src=\"/", "src=\"./")
            .replace("href=\"/", "href=\"./")
            .replace("url(/", "url(./")
            .replace("from \"/", "from \"./")
            .replace("import(\"/", "import(\"./");
        fs::write(&file, text).map_err(|e| format!("Impossible d'ecrire {}: {e}", file.display()))?;
    }
    Ok(())
}

fn list_files(root: &Path) -> Result<Vec<PathBuf>, String> {
    let mut files = Vec::new();
    if !root.exists() {
        return Ok(files);
    }
    for entry in fs::read_dir(root).map_err(|e| format!("Impossible de lire {}: {e}", root.display()))? {
        let entry = entry.map_err(|e| e.to_string())?;
        let path = entry.path();
        if path.is_dir() {
            files.extend(list_files(&path)?);
        } else {
            files.push(path);
        }
    }
    Ok(files)
}

fn copy_desktop_artifacts(project_dir: &Path, output_dir: &Path, app_name: &str, stdout_log: &Path) -> Result<(), String> {
    append_log(stdout_log, "\n==> Copie des fichiers Windows\n")?;
    let release_dir = project_dir.join("src-tauri").join("target").join("release");
    if !release_dir.exists() {
        return Err(format!("Dossier release introuvable: {}", release_dir.display()));
    }

    let mut copied = 0usize;
    for entry in fs::read_dir(&release_dir).map_err(|e| format!("Impossible de lire {}: {e}", release_dir.display()))? {
        let entry = entry.map_err(|e| e.to_string())?;
        let path = entry.path();
        let is_exe = path
            .extension()
            .and_then(|ext| ext.to_str())
            .map(|ext| ext.eq_ignore_ascii_case("exe"))
            .unwrap_or(false);
        if path.is_file() && is_exe {
            let target = output_dir.join(format!("{}.exe", artifact_file_stem(app_name, "application")));
            if target.exists() {
                fs::remove_file(&target).map_err(|e| format!("Impossible de supprimer ancien EXE: {e}"))?;
            }
            fs::copy(&path, &target).map_err(|e| format!("Impossible de copier EXE {}: {e}", path.display()))?;
            append_log(stdout_log, &format!("Copie: {}\n", target.display()))?;
            copied += 1;
        }
    }

    let bundle_dir = release_dir.join("bundle");
    if bundle_dir.exists() {
        for artifact in list_files(&bundle_dir)? {
            let ext = artifact
                .extension()
                .and_then(|ext| ext.to_str())
                .map(|ext| ext.to_ascii_lowercase())
                .unwrap_or_default();
            if matches!(ext.as_str(), "exe" | "msi" | "msix") {
                let target = output_dir.join(artifact.file_name().unwrap_or_default());
                if target.exists() {
                    fs::remove_file(&target).map_err(|e| format!("Impossible de supprimer ancien bundle: {e}"))?;
                }
                fs::copy(&artifact, &target)
                    .map_err(|e| format!("Impossible de copier bundle {}: {e}", artifact.display()))?;
                append_log(stdout_log, &format!("Copie: {}\n", target.display()))?;
                copied += 1;
            }
        }
    }

    if copied == 0 {
        return Err(format!("Aucun EXE trouve dans {}", release_dir.display()));
    }
    Ok(())
}

fn copy_and_sign_artifacts(
    toolchain_dir: &Path,
    project_dir: &Path,
    output_dir: &Path,
    app_name: &str,
    stdout_log: &Path,
    stderr_log: &Path,
) -> Result<(), String> {
    append_log(stdout_log, "\n==> Copie des APK/AAB\n")?;
    let outputs_root = project_dir.join("src-tauri").join("gen").join("android").join("app").join("build").join("outputs");
    if !outputs_root.exists() {
        return Err(format!("Dossier de sortie Gradle introuvable: {}", outputs_root.display()));
    }
    let artifacts = list_files(&outputs_root)?
        .into_iter()
        .filter(|path| {
            path.extension()
                .and_then(|ext| ext.to_str())
                .map(|ext| ext.eq_ignore_ascii_case("apk") || ext.eq_ignore_ascii_case("aab"))
                .unwrap_or(false)
        })
        .collect::<Vec<_>>();
    if artifacts.is_empty() {
        return Err(format!("Aucun APK ou AAB trouve dans {}", outputs_root.display()));
    }
    let file_stem = artifact_file_stem(app_name, "application");
    for artifact in artifacts {
        let ext = artifact.extension().and_then(|e| e.to_str()).unwrap_or_default();
        if ext.eq_ignore_ascii_case("apk") {
            let apk_name = format!("{file_stem}.apk");
            let target = output_dir.join(apk_name);
            sign_apk(toolchain_dir, &artifact, &target, stdout_log, stderr_log)?;
            append_log(stdout_log, &format!("Copie: {}\n", target.display()))?;
        } else {
            let target = output_dir.join(format!("{file_stem}.aab"));
            fs::copy(&artifact, &target).map_err(|e| format!("Impossible de copier AAB: {e}"))?;
            append_log(stdout_log, &format!("Copie: {}\n", target.display()))?;
        }
    }
    Ok(())
}

fn sign_apk(
    toolchain_dir: &Path,
    apk_path: &Path,
    output_path: &Path,
    stdout_log: &Path,
    stderr_log: &Path,
) -> Result<(), String> {
    let build_tools = toolchain_dir.join("runtimes").join("android-sdk").join("build-tools").join("35.0.0");
    let zipalign = build_tools.join("zipalign.exe");
    let apksigner = build_tools.join("apksigner.bat");
    require_file(&zipalign, "zipalign")?;
    require_file(&apksigner, "apksigner")?;
    let keystore = ensure_debug_keystore(toolchain_dir, stdout_log, stderr_log)?;
    let aligned = std::env::temp_dir().join(format!("aligned-{}.apk", timestamp()?));
    if output_path.exists() {
        fs::remove_file(output_path).map_err(|e| format!("Impossible de supprimer ancien APK: {e}"))?;
    }
    run_logged(
        Command::new(&zipalign).args(["-p", "-f", "4"]).arg(apk_path).arg(&aligned),
        stdout_log,
        stderr_log,
        "zipalign",
    )?;
    run_logged(
        Command::new(&apksigner)
            .args([
                "sign",
                "--v4-signing-enabled",
                "false",
                "--ks-type",
                "JKS",
                "--ks-key-alias",
                "androiddebugkey",
                "--ks-pass",
                "pass:android",
                "--key-pass",
                "pass:android",
                "--out",
            ])
            .arg(output_path)
            .arg("--ks")
            .arg(&keystore)
            .arg(&aligned)
            .envs(build_env(toolchain_dir)),
        stdout_log,
        stderr_log,
        "apksigner sign",
    )?;
    run_logged(
        Command::new(&apksigner)
            .args(["verify", "--verbose", "--print-certs"])
            .arg(output_path)
            .envs(build_env(toolchain_dir)),
        stdout_log,
        stderr_log,
        "apksigner verify",
    )?;
    let _ = fs::remove_file(aligned);
    Ok(())
}

fn ensure_debug_keystore(toolchain_dir: &Path, stdout_log: &Path, stderr_log: &Path) -> Result<PathBuf, String> {
    let signing_dir = toolchain_dir.join("debug-signing");
    let keystore = signing_dir.join("android-debug.keystore");
    fs::create_dir_all(&signing_dir).map_err(|e| format!("Impossible de creer debug-signing: {e}"))?;
    let keytool = toolchain_dir.join("runtimes").join("jdk-17").join("bin").join("keytool.exe");
    require_file(&keytool, "keytool")?;
    if keystore.exists() && validate_debug_keystore(&keytool, &keystore, stdout_log, stderr_log).is_ok() {
        return Ok(keystore);
    }
    if keystore.exists() {
        append_log(stdout_log, &format!("Keystore invalide, regeneration: {}\n", keystore.display()))?;
        fs::remove_file(&keystore).map_err(|e| format!("Impossible de supprimer le keystore invalide: {e}"))?;
    }
    run_logged(
        Command::new(&keytool)
            .args([
                "-genkeypair",
                "-v",
                "-storetype",
                "JKS",
                "-storepass",
                "android",
                "-alias",
                "androiddebugkey",
                "-keypass",
                "android",
                "-keyalg",
                "RSA",
                "-keysize",
                "2048",
                "-validity",
                "10000",
                "-dname",
                "CN=Android Debug,O=Android,C=US",
                "-keystore",
            ])
            .arg(&keystore),
        stdout_log,
        stderr_log,
        "keytool debug keystore",
    )?;
    validate_debug_keystore(&keytool, &keystore, stdout_log, stderr_log)?;
    Ok(keystore)
}

fn validate_debug_keystore(
    keytool: &Path,
    keystore: &Path,
    stdout_log: &Path,
    stderr_log: &Path,
) -> Result<(), String> {
    run_logged(
        Command::new(keytool)
            .args([
                "-list",
                "-storetype",
                "JKS",
                "-storepass",
                "android",
                "-alias",
                "androiddebugkey",
                "-keystore",
            ])
            .arg(keystore),
        stdout_log,
        stderr_log,
        "keytool validate debug keystore",
    )
}

fn stable_path_hash(path: &Path) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    path.to_string_lossy().to_lowercase().hash(&mut hasher);
    hasher.finish()
}

fn inspect_path(install_dir: &Path) -> DirectoryStatus {
    let checks = vec![
        ("Node.js", "runtimes/nodejs/node.exe", true),
        ("npm", "runtimes/nodejs/npm.cmd", true),
        ("JDK 17", "runtimes/jdk-17/bin/java.exe", true),
        ("Cargo", "runtimes/cargo/bin/cargo.exe", true),
        ("Rustup toolchains", "runtimes/rustup/toolchains", true),
        ("Android sdkmanager", "runtimes/android-sdk/cmdline-tools/latest/bin/sdkmanager.bat", true),
        ("Android platform-tools", "runtimes/android-sdk/platform-tools/adb.exe", true),
        ("Android platform android-36", "runtimes/android-sdk/platforms/android-36/android.jar", true),
        ("Android build-tools 35.0.0", "runtimes/android-sdk/build-tools/35.0.0/apksigner.bat", true),
        ("Android NDK 27", "runtimes/android-sdk/ndk/27.0.12077973", true),
    ];

    let tools: Vec<ToolStatus> = checks
        .into_iter()
        .map(|(name, rel, required)| status_for(install_dir, name, rel, required))
        .collect();

    let generated_files = vec![
        status_for(install_dir, "Environnement CMD", "env.cmd", true),
        status_for(install_dir, "Guide local", "README_TOOLCHAIN.txt", false),
    ];

    let ready = tools
        .iter()
        .chain(generated_files.iter())
        .filter(|item| item.required)
        .all(|item| item.found);

    DirectoryStatus {
        install_dir: install_dir.to_string_lossy().to_string(),
        ready,
        tools,
        generated_files,
    }
}

fn normalize_toolchain_root(path: &Path) -> PathBuf {
    let normalized = path.to_path_buf();
    if normalized
        .file_name()
        .and_then(|name| name.to_str())
        .map(|name| name.eq_ignore_ascii_case("runtimes"))
        .unwrap_or(false)
    {
        return normalized
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or(normalized);
    }

    if normalized.join("nodejs").exists()
        && normalized.join("jdk-17").exists()
        && normalized.join("android-sdk").exists()
    {
        return normalized
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or(normalized);
    }

    normalized
}

fn normalize_config_path(path: &str) -> String {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    normalize_toolchain_root(Path::new(trimmed))
        .to_string_lossy()
        .to_string()
}

fn default_if_empty(value: &str, default_value: &str) -> String {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        default_value.to_string()
    } else {
        trimmed.to_string()
    }
}

fn normalize_apps(
    apps: Vec<AppConfig>,
    legacy_project_dir: &str,
    legacy_app_name: &str,
    legacy_app_identifier: &str,
    legacy_output_dir: &str,
) -> Vec<AppConfig> {
    let mut normalized = Vec::new();
    for app in apps {
        let project_dir = app.project_dir.trim();
        if project_dir.is_empty() {
            continue;
        }
        let name = default_if_empty(&app.name, "Generated Android App");
        normalized.push(AppConfig {
            id: default_if_empty(&app.id, &stable_path_hash_string(project_dir)),
            name: name.clone(),
            project_dir: project_dir.to_string(),
            app_identifier: default_if_empty(&app.app_identifier, &identifier_from_name(&name)),
            output_dir: app.output_dir.trim().to_string(),
        });
    }

    let legacy_project_dir = legacy_project_dir.trim();
    if !legacy_project_dir.is_empty() && !normalized.iter().any(|app| app.project_dir.eq_ignore_ascii_case(legacy_project_dir)) {
        let name = default_if_empty(legacy_app_name, "Generated Android App");
        normalized.push(AppConfig {
            id: stable_path_hash_string(legacy_project_dir),
            name: name.clone(),
            project_dir: legacy_project_dir.to_string(),
            app_identifier: default_if_empty(legacy_app_identifier, &identifier_from_name(&name)),
            output_dir: legacy_output_dir.trim().to_string(),
        });
    }
    normalized
}

fn identifier_from_name(name: &str) -> String {
    let slug = sanitize_project_name(name).replace('-', ".");
    if slug.is_empty() {
        "com.generated.androidapp".to_string()
    } else {
        format!("com.generated.{slug}")
    }
}

fn stable_path_hash_string(value: &str) -> String {
    format!("app-{}", stable_path_hash(Path::new(value)))
}

fn artifact_file_stem(value: &str, default_value: &str) -> String {
    let mut result = String::new();
    for ch in value.trim().chars() {
        if matches!(ch, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') || ch.is_control() {
            result.push('-');
        } else {
            result.push(ch);
        }
    }
    let result = result.trim().trim_matches('.').to_string();
    if result.is_empty() {
        default_value.to_string()
    } else {
        result
    }
}

fn timestamp() -> Result<u64, String> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .map_err(|e| e.to_string())
}

fn app_dir() -> Result<PathBuf, String> {
    std::env::current_exe()
        .map_err(|e| format!("Impossible de trouver l'executable courant: {e}"))?
        .parent()
        .map(Path::to_path_buf)
        .ok_or_else(|| "Impossible de trouver le dossier de l'executable.".to_string())
}

fn app_log_dir() -> Result<PathBuf, String> {
    let dir = app_dir()?.join("logs");
    fs::create_dir_all(&dir).map_err(|e| format!("Impossible de creer {}: {e}", dir.display()))?;
    Ok(dir)
}

fn sanitize_project_name(value: &str) -> String {
    let mut result = String::new();
    for ch in value.trim().chars() {
        if ch.is_ascii_alphanumeric() {
            result.push(ch.to_ascii_lowercase());
        } else if matches!(ch, '-' | '_' | ' ') && !result.ends_with('-') {
            result.push('-');
        }
    }
    result.trim_matches('-').to_string()
}

fn write_utf8(path: &Path, text: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("Impossible de creer {}: {e}", parent.display()))?;
    }
    fs::write(path, text).map_err(|e| format!("Impossible d'ecrire {}: {e}", path.display()))
}

fn create_vite_files(project_dir: &Path, project_name: &str) -> Result<(), String> {
    fs::create_dir_all(project_dir).map_err(|e| format!("Impossible de creer le projet: {e}"))?;
    fs::create_dir_all(project_dir.join("src")).map_err(|e| format!("Impossible de creer src: {e}"))?;
    fs::create_dir_all(project_dir.join(".vscode")).map_err(|e| format!("Impossible de creer .vscode: {e}"))?;

    write_utf8(
        &project_dir.join("package.json"),
        &format!(
            r#"{{
  "name": "{project_name}",
  "version": "1.0.0",
  "private": true,
  "type": "module",
  "scripts": {{
    "dev": "vite --host 127.0.0.1",
    "build": "tsc && vite build",
    "build:watch": "vite build --watch",
    "preview": "vite preview --host 127.0.0.1"
  }},
  "dependencies": {{}},
  "devDependencies": {{
    "typescript": "^5.9.3",
    "vite": "^7.2.4"
  }}
}}
"#
        ),
    )?;
    write_utf8(
        &project_dir.join("index.html"),
        r#"<!doctype html>
<html lang="fr">
  <head>
    <meta charset="UTF-8" />
    <meta name="viewport" content="width=device-width, initial-scale=1.0" />
    <title>Vite TypeScript App</title>
  </head>
  <body>
    <div id="app"></div>
    <script type="module" src="/src/main.ts"></script>
  </body>
</html>
"#,
    )?;
    write_utf8(
        &project_dir.join("src").join("main.ts"),
        r##"import "./style.css";

function getAppRoot(): HTMLElement {
  const existing = document.querySelector<HTMLElement>("#app");

  if (existing) {
    return existing;
  }

  const created = document.createElement("div");
  created.id = "app";
  document.body.appendChild(created);
  return created;
}

const app = getAppRoot();

app.innerHTML = `
  <section class="shell">
    <h1>Vite TypeScript</h1>
    <p>Modifie <code>src/main.ts</code>, le dossier <code>dist</code> sera reconstruit par le watch.</p>
    <button id="counter" type="button">0</button>
  </section>
`;

let count = 0;
const counter = document.querySelector<HTMLButtonElement>("#counter");

counter?.addEventListener("click", () => {
  count += 1;
  counter.textContent = String(count);
});
"##,
    )?;
    write_utf8(
        &project_dir.join("src").join("style.css"),
        r#":root {
  color-scheme: dark;
  font-family: Inter, Segoe UI, Arial, sans-serif;
  background: #11161c;
  color: #eef3f8;
}

body {
  margin: 0;
  min-height: 100vh;
  display: grid;
  place-items: center;
}

.shell {
  width: min(520px, calc(100vw - 32px));
  border: 1px solid #2a3642;
  border-radius: 8px;
  padding: 28px;
  background: #171f27;
}

h1 {
  margin: 0 0 10px;
}

p {
  color: #aeb9c5;
  line-height: 1.5;
}

button {
  min-width: 88px;
  height: 40px;
  border: 0;
  border-radius: 6px;
  background: #62b3ff;
  color: #071018;
  font-weight: 800;
}
"#,
    )?;
    write_utf8(
        &project_dir.join("tsconfig.json"),
        r#"{
  "compilerOptions": {
    "target": "ES2022",
    "useDefineForClassFields": true,
    "module": "ESNext",
    "lib": ["ES2022", "DOM", "DOM.Iterable"],
    "types": [],
    "skipLibCheck": true,
    "moduleResolution": "bundler",
    "allowImportingTsExtensions": true,
    "verbatimModuleSyntax": true,
    "moduleDetection": "force",
    "noEmit": true,
    "strict": true,
    "noUnusedLocals": true,
    "noUnusedParameters": true,
    "noFallthroughCasesInSwitch": true
  },
  "include": ["src"]
}
"#,
    )?;
    write_utf8(
        &project_dir.join("vite.config.ts"),
        r#"import { defineConfig } from "vite";

export default defineConfig({
  base: "./",
  server: {
    headers: {
      "Cache-Control": "no-store, max-age=0",
      "Pragma": "no-cache",
      "Expires": "0"
    }
  },
  build: {
    outDir: "dist",
    emptyOutDir: true
  }
});
"#,
    )?;
    write_utf8(
        &project_dir.join(".vscode").join("tasks.json"),
        r#"{
  "version": "2.0.0",
  "tasks": [
    {
      "label": "Vite build watch",
      "type": "shell",
      "command": "npm run build:watch",
      "isBackground": true,
      "problemMatcher": []
    }
  ]
}
"#,
    )?;
    write_utf8(
        &project_dir.join(".vscode").join("settings.json"),
        r#"{
  "typescript.tsdk": "node_modules/typescript/lib"
}
"#,
    )?;
    write_utf8(
        &project_dir.join(".gitignore"),
        "node_modules\ndist\n.vite\n",
    )
}

fn config_paths() -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            paths.push(dir.join("tauri-android-builder-config.json"));
        }
    }
    paths.push(std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::temp_dir())
        .join("TauriAndroidToolchainManager")
        .join("tauri-android-builder-config.json"));
    paths
}

fn status_for(install_dir: &Path, name: &'static str, rel: &str, required: bool) -> ToolStatus {
    let path = install_dir.join(rel.replace('/', "\\"));
    ToolStatus {
        name,
        path: path.to_string_lossy().to_string(),
        found: path.exists(),
        required,
    }
}

fn read_tail(path: &Path, max_lines: usize) -> String {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(_) => return String::new(),
    };
    let mut reader = BufReader::new(file);
    let mut text = String::new();
    if reader.read_to_string(&mut text).is_err() {
        return String::new();
    }
    let lines: Vec<&str> = text.lines().rev().take(max_lines).collect();
    lines.into_iter().rev().collect::<Vec<&str>>().join("\n")
}

fn main() {
    tauri::Builder::default()
        .manage(Arc::new(AppState::default()))
        .invoke_handler(tauri::generate_handler![
            choose_directory,
            load_build_config,
            save_build_config,
            inspect_directory,
            start_install,
            start_build,
            start_build_exe,
            create_vite_project,
            inspect_vite_dist,
            start_vite_build,
            start_vite_watch,
            start_vite_dev,
            open_project_application,
            open_project_vscode,
            launch_project_app,
            status,
            stop_task
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
