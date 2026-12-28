//! Real host project registry: persisted workspaces and their path validation.
//!
//! The default project is initialized from the host's `--cwd` (HELMR_CWD in the launcher) so the
//! single-workspace flow keeps working. Additional projects are real existing directories added
//! through the T3 UI and stored in `projects.json` under the host state directory.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

pub const DEFAULT_PROJECT_ID: &str = "helmr-project";

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Project {
    pub id: String,
    pub title: String,
    pub workspace_root: String,
    #[serde(default)]
    pub created_at: u64,
    #[serde(default)]
    pub updated_at: u64,
    #[serde(default)]
    pub archived_at: Option<u64>,
    #[serde(default)]
    pub default_thread_env_mode: Option<String>,
    #[serde(default)]
    pub default_provider: Option<String>,
    #[serde(default)]
    pub default_model: Option<String>,
    #[serde(default)]
    pub default_runtime_mode: Option<String>,
}

impl Project {
    pub fn summary(&self) -> serde_json::Value {
        serde_json::json!({
            "id": self.id,
            "title": self.title,
            "workspaceRoot": self.workspace_root,
            "createdAt": self.created_at,
            "updatedAt": self.updated_at,
            "archivedAt": self.archived_at,
            "defaultThreadEnvMode": self.default_thread_env_mode,
            "defaultModelSelection": self.default_provider.as_ref().zip(self.default_model.as_ref()).map(|(provider, model)| serde_json::json!({
                "instanceId": provider,
                "model": model,
            })),
            "defaultRuntimeMode": self.default_runtime_mode,
        })
    }

    pub fn root_path(&self) -> PathBuf {
        PathBuf::from(&self.workspace_root)
    }
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|time| time.as_millis() as u64).unwrap_or(0)
}

pub fn title_for(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "workspace".into())
}

fn canonical_root(cwd: &Path) -> PathBuf {
    std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf())
}

/// Loads the persisted registry or initializes it from the default cwd. The default project is
/// always present so older state (threads without project ids) remains readable.
pub fn load_or_initialize(state_dir: &Path, cwd: &Path) -> Vec<Project> {
    let path = state_dir.join("projects.json");
    let from_file: Option<Vec<Project>> =
        std::fs::read(&path).ok().and_then(|bytes| serde_json::from_slice(&bytes).ok());
    let mut loaded =
        from_file.as_ref().filter(|projects| !projects.is_empty()).cloned().unwrap_or_default();
    loaded.retain(|project| valid_project_id(&project.id) && !project.workspace_root.is_empty());
    if loaded.is_empty() {
        let canonical = canonical_root(cwd);
        let created_at = now_ms();
        loaded.push(Project {
            id: DEFAULT_PROJECT_ID.into(),
            title: title_for(&canonical),
            workspace_root: canonical.display().to_string(),
            created_at,
            updated_at: created_at,
            archived_at: None,
            default_thread_env_mode: None,
            default_provider: None,
            default_model: None,
            default_runtime_mode: None,
        });
        let _ = persist(state_dir, &loaded);
    }
    loaded
}

pub fn persist(state_dir: &Path, projects: &[Project]) -> Result<(), String> {
    crate::secure_fs::secure_dir(state_dir)
        .map_err(|error| format!("cannot create state dir: {error}"))?;
    let path = state_dir.join("projects.json");
    let tmp = state_dir.join(format!("projects.json.tmp-{}", std::process::id()));
    let bytes = serde_json::to_vec_pretty(projects)
        .map_err(|error| format!("cannot encode projects: {error}"))?;
    crate::secure_fs::write_private(&tmp, &bytes)
        .map_err(|error| format!("cannot write {}: {error}", tmp.display()))?;
    if std::fs::rename(&tmp, &path).is_err() {
        let _ = std::fs::remove_file(&path);
        std::fs::rename(&tmp, &path)
            .map_err(|error| format!("cannot replace {}: {error}", path.display()))?;
    }
    Ok(())
}

pub fn valid_project_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 80
        && id.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
}

/// Real existing-directory validation. Relative paths, files, missing paths and escapes from a
/// canonical existing directory are refused with a typed message.
pub fn canonical_existing_dir(raw: &str) -> Result<PathBuf, String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err("The project path is empty.".into());
    }
    let path = Path::new(raw);
    if !path.is_absolute() {
        return Err(format!("The project path must be absolute: {raw}"));
    }
    let canonical = std::fs::canonicalize(path).map_err(|error| {
        format!("The project directory does not exist or cannot be read: {raw} ({error})")
    })?;
    let meta = std::fs::metadata(&canonical)
        .map_err(|error| format!("Cannot inspect the project directory: {error}"))?;
    if !meta.is_dir() {
        return Err(format!("The project path is not a directory: {raw}"));
    }
    Ok(canonical)
}

fn generated_id(projects: &[Project]) -> String {
    let mut n = projects.len() + 1;
    loop {
        let id = format!("prj-{n}");
        if !projects.iter().any(|project| project.id == id) {
            return id;
        }
        n += 1;
    }
}

pub fn project_for_thread<'a>(
    projects: &'a [Project],
    project_id: Option<&str>,
) -> Option<&'a Project> {
    project_id
        .and_then(|id| projects.iter().find(|project| project.id == id))
        .or_else(|| projects.iter().find(|project| project.id == DEFAULT_PROJECT_ID))
        .or_else(|| projects.first())
}

/// Adds an existing directory as a project. Returns the project id; an already registered folder
/// reuses its project (and unarchives it) instead of duplicating.
pub fn create_project(
    projects: &mut Vec<Project>,
    requested_id: Option<&str>,
    title: Option<&str>,
    workspace_root: &str,
) -> Result<String, String> {
    let canonical = canonical_existing_dir(workspace_root)?;
    let root = canonical.display().to_string();
    if let Some(existing) = projects.iter_mut().find(|project| {
        std::fs::canonicalize(&project.workspace_root)
            .map(|path| path == canonical)
            .unwrap_or_else(|_| project.workspace_root.eq_ignore_ascii_case(&root))
    }) {
        existing.archived_at = None;
        existing.updated_at = now_ms();
        return Ok(existing.id.clone());
    }
    let id = match requested_id.map(str::trim).filter(|id| !id.is_empty()) {
        Some(id) if valid_project_id(id) => {
            if projects.iter().any(|project| project.id == id) {
                return Err(format!("A project with id '{id}' already exists."));
            }
            id.to_string()
        }
        Some(id) => return Err(format!("Invalid project id: {id}")),
        None => generated_id(projects),
    };
    let now = now_ms();
    let title = title
        .map(str::trim)
        .filter(|title| !title.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| title_for(&canonical));
    projects.push(Project {
        id: id.clone(),
        title,
        workspace_root: root,
        created_at: now,
        updated_at: now,
        archived_at: None,
        default_thread_env_mode: None,
        default_provider: None,
        default_model: None,
        default_runtime_mode: None,
    });
    Ok(id)
}

/// Applies the subset of project.update HelmR supports: title, workspace root, archived flag and
/// the project's default thread environment mode (local / worktree).
pub fn update_project(
    projects: &mut [Project],
    id: &str,
    patch: &serde_json::Value,
) -> Result<(), String> {
    let project = projects
        .iter_mut()
        .find(|project| project.id == id)
        .ok_or_else(|| format!("Unknown project: {id}"))?;
    if let Some(title) = patch.get("title").and_then(serde_json::Value::as_str) {
        let title = title.trim();
        if !title.is_empty() {
            project.title = title.to_string();
        }
    }
    if let Some(root) = patch.get("workspaceRoot").and_then(serde_json::Value::as_str) {
        let canonical = canonical_existing_dir(root)?;
        project.workspace_root = canonical.display().to_string();
    }
    if let Some(archived) = patch.get("archived").and_then(serde_json::Value::as_bool) {
        project.archived_at = archived.then(now_ms);
    }
    if let Some(value) = patch.get("defaultModelSelection") {
        match value {
            serde_json::Value::Null => {
                project.default_provider = None;
                project.default_model = None;
            }
            serde_json::Value::Object(selection) => {
                let provider = selection
                    .get("instanceId")
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty());
                let model = selection
                    .get("model")
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty());
                match (provider, model) {
                    (Some(provider), Some(model)) => {
                        project.default_provider = Some(provider.to_string());
                        project.default_model = Some(model.to_string());
                    }
                    _ => {
                        return Err(
                            "defaultModelSelection needs instanceId and model or null.".into()
                        );
                    }
                }
            }
            _ => return Err("defaultModelSelection must be an object or null.".into()),
        }
    }
    if let Some(value) = patch.get("defaultRuntimeMode") {
        match value {
            serde_json::Value::Null => project.default_runtime_mode = None,
            serde_json::Value::String(mode)
                if matches!(
                    mode.as_str(),
                    "approval-required" | "auto-accept-edits" | "auto" | "full-access"
                ) =>
            {
                project.default_runtime_mode = Some(mode.clone());
            }
            _ => return Err("defaultRuntimeMode is not a supported runtime mode.".into()),
        }
    }
    if let Some(value) = patch.get("defaultThreadEnvMode") {
        let mode = match value {
            serde_json::Value::Null => None,
            serde_json::Value::String(mode) if mode == "local" || mode == "worktree" => {
                Some(mode.clone())
            }
            _ => return Err("defaultThreadEnvMode must be 'local', 'worktree' or null.".into()),
        };
        project.default_thread_env_mode = mode;
    }
    project.updated_at = now_ms();
    Ok(())
}

pub fn remove_project(projects: &mut Vec<Project>, id: &str) -> Result<Project, String> {
    let index = projects
        .iter()
        .position(|project| project.id == id)
        .ok_or_else(|| format!("Unknown project: {id}"))?;
    Ok(projects.remove(index))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let root =
            std::env::temp_dir().join(format!("helmr-projects-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    #[test]
    fn initializes_default_project_and_persists_added_real_directories() {
        let base = scratch("registry");
        let state = base.join("state");
        let default_dir = base.join("workspace-a");
        let second_dir = base.join("workspace-b");
        std::fs::create_dir_all(&default_dir).unwrap();
        std::fs::create_dir_all(&second_dir).unwrap();
        let mut projects = load_or_initialize(&state, &default_dir);
        assert_eq!(projects.len(), 1);
        assert_eq!(projects[0].id, DEFAULT_PROJECT_ID);
        assert_eq!(
            PathBuf::from(&projects[0].workspace_root),
            std::fs::canonicalize(&default_dir).unwrap()
        );
        let id = create_project(
            &mut projects,
            Some("prj-2"),
            Some("Workspace B"),
            &second_dir.to_string_lossy(),
        )
        .unwrap();
        assert_eq!(id, "prj-2");
        persist(&state, &projects).unwrap();
        let mut reloaded = load_or_initialize(&state, &default_dir);
        assert_eq!(reloaded.len(), 2);
        assert!(reloaded.iter().any(|project| project.id == "prj-2"
            && project.title == "Workspace B"
            && project.workspace_root
                == std::fs::canonicalize(&second_dir).unwrap().display().to_string()));
        // Re-adding the same real folder reuses the project.
        let again =
            create_project(&mut reloaded, None, None, &second_dir.to_string_lossy()).unwrap();
        assert_eq!(again, "prj-2");
        assert_eq!(reloaded.len(), 2);
        // Project settings patch.
        let mut projects = reloaded;
        update_project(
            &mut projects,
            "prj-2",
            &serde_json::json!({"defaultThreadEnvMode":"worktree","title":"Renamed"}),
        )
        .unwrap();
        update_project(
            &mut projects,
            "prj-2",
            &serde_json::json!({
                "defaultModelSelection": {"instanceId":"opencode-go","model":"deepseek-v4.1-flash"},
                "defaultRuntimeMode": "auto"
            }),
        )
        .unwrap();
        let updated = projects.iter().find(|p| p.id == "prj-2").unwrap();
        assert_eq!(updated.title, "Renamed");
        assert_eq!(updated.default_thread_env_mode.as_deref(), Some("worktree"));
        assert_eq!(updated.default_provider.as_deref(), Some("opencode-go"));
        assert_eq!(updated.default_model.as_deref(), Some("deepseek-v4.1-flash"));
        assert_eq!(updated.default_runtime_mode.as_deref(), Some("auto"));
        assert_eq!(updated.summary()["defaultModelSelection"]["model"], "deepseek-v4.1-flash");
        update_project(
            &mut projects,
            "prj-2",
            &serde_json::json!({"defaultModelSelection": null, "defaultRuntimeMode": null}),
        )
        .unwrap();
        let cleared = projects.iter().find(|p| p.id == "prj-2").unwrap();
        assert!(cleared.default_model.is_none());
        assert!(cleared.default_runtime_mode.is_none());
        let removed = remove_project(&mut projects, DEFAULT_PROJECT_ID).unwrap();
        assert_eq!(removed.id, DEFAULT_PROJECT_ID);
        assert_eq!(projects.len(), 1);
        persist(&state, &projects).unwrap();
        let reloaded = load_or_initialize(&state, &default_dir);
        assert_eq!(reloaded.len(), 1);
        assert!(reloaded.iter().all(|project| project.id != DEFAULT_PROJECT_ID));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn rejects_missing_relative_file_and_bad_project_ids() {
        let base = scratch("validation");
        let file = base.join("not-a-dir.txt");
        std::fs::write(&file, "x").unwrap();
        assert!(
            canonical_existing_dir(&file.to_string_lossy())
                .unwrap_err()
                .contains("not a directory")
        );
        assert!(canonical_existing_dir("relative/folder").unwrap_err().contains("absolute"));
        assert!(canonical_existing_dir(&base.join("missing").to_string_lossy()).is_err());
        let mut projects = load_or_initialize(&base.join("state"), &base);
        let extra = base.join("extra");
        std::fs::create_dir_all(&extra).unwrap();
        assert!(
            create_project(&mut projects, Some("../bad"), None, &extra.to_string_lossy()).is_err()
        );
        assert!(
            create_project(&mut projects, Some("bad id"), None, &extra.to_string_lossy()).is_err()
        );
        let _ = std::fs::remove_dir_all(&base);
    }
}
