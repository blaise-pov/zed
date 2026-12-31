use super::tool_permissions::{
    SensitiveSettingsKind, authorize_symlink_escapes, canonicalize_worktree_roots,
    check_profile_write_scope, collect_symlink_escapes, is_path_in_profile_write_scope,
    rebase_task_worktree_path, resolve_creatable_global_skill_descendant_path,
    resolve_global_skill_descendant_path, resolve_tool_project_path, sensitive_settings_kind,
};
use crate::{
    AgentTool, ToolCallEventStream, ToolInput, ToolPermissionDecision,
    authorize_with_sensitive_settings, decide_permission_for_paths_with_profile,
};
use agent_client_protocol::schema::v2 as acp;
use agent_settings::{AgentPermissionMode, AgentSettings};
use futures::FutureExt as _;
use gpui::{App, Entity, Task};
use project::Project;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use settings::Settings;
use std::path::Path;
use std::sync::Arc;
use util::markdown::MarkdownInlineCode;

/// Copies a file or directory in the project, and returns confirmation that the copy succeeded.
/// Directory contents will be copied recursively.
///
/// This tool should be used when it's desirable to create a copy of a file or directory without modifying the original.
/// It's much more efficient than doing this by separately reading and then writing the file or directory's contents, so this tool should be preferred over that approach whenever copying is the goal.
/// The only supported paths outside the project are descendants of `~/.agents/skills`, for global agent skills.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct CopyPathToolInput {
    /// The source path of the file or directory to copy.
    /// If a directory is specified, its contents will be copied recursively.
    ///
    /// <example>
    /// If the project has the following files:
    ///
    /// - directory1/a/something.txt
    /// - directory2/a/things.txt
    /// - directory3/a/other.txt
    ///
    /// You can copy the first file by providing a source_path of "directory1/a/something.txt"
    /// </example>
    pub source_path: String,
    /// The destination path where the file or directory should be copied to.
    ///
    /// <example>
    /// To copy "directory1/a/something.txt" to "directory2/b/copy.txt", provide a destination_path of "directory2/b/copy.txt"
    /// </example>
    pub destination_path: String,
}

pub struct CopyPathTool {
    project: Entity<Project>,
}

impl CopyPathTool {
    pub fn new(project: Entity<Project>) -> Self {
        Self { project }
    }
}

impl AgentTool for CopyPathTool {
    type Input = CopyPathToolInput;
    type Output = String;

    const NAME: &'static str = "copy_path";

    fn kind() -> acp::ToolKind {
        acp::ToolKind::Move
    }

    fn initial_title(
        &self,
        input: Result<Self::Input, serde_json::Value>,
        _cx: &mut App,
    ) -> ui::SharedString {
        if let Ok(input) = input {
            let src = MarkdownInlineCode(&input.source_path);
            let dest = MarkdownInlineCode(&input.destination_path);
            format!("Copy {src} to {dest}").into()
        } else {
            "Copy path".into()
        }
    }

    fn run(
        self: Arc<Self>,
        input: ToolInput<Self::Input>,
        event_stream: ToolCallEventStream,
        cx: &mut App,
    ) -> Task<Result<Self::Output, Self::Output>> {
        let project = self.project.clone();
        cx.spawn(async move |cx| {
            let input = input.recv().await.map_err(|e| e.to_string())?;
            let fs = project.read_with(cx, |project, _cx| project.fs().clone());
            let canonical_roots = canonicalize_worktree_roots(&project, &fs, cx).await;
            let task_worktree = cx.update(|cx| event_stream.task_worktree(cx));

            let global_source_path =
                resolve_global_skill_descendant_path(Path::new(&input.source_path), fs.as_ref())
                    .await;
            let global_destination_path = resolve_creatable_global_skill_descendant_path(
                Path::new(&input.destination_path),
                fs.as_ref(),
            )
            .await;

            // Resolve both paths against every worktree (including invisible task
            // worktrees), rebasing relative paths onto the session task worktree.
            let resolve_effective = |raw: &str, is_global: bool| -> String {
                if is_global {
                    raw.to_string()
                } else if let Some(task_worktree) = task_worktree.as_deref() {
                    rebase_task_worktree_path(task_worktree, Path::new(raw))
                        .to_string_lossy()
                        .into_owned()
                } else {
                    raw.to_string()
                }
            };
            let source_effective = resolve_effective(&input.source_path, global_source_path.is_some());
            let destination_effective =
                resolve_effective(&input.destination_path, global_destination_path.is_some());
            let resolved_source = if global_source_path.is_some() {
                None
            } else {
                project.read_with(cx, |project, cx| {
                    resolve_tool_project_path(project, task_worktree.as_deref(), &input.source_path, cx).ok()
                })
            };
            let resolved_destination = if global_destination_path.is_some() {
                None
            } else {
                project.read_with(cx, |project, cx| {
                    resolve_tool_project_path(project, task_worktree.as_deref(), &input.destination_path, cx).ok()
                })
            };

            let paths = vec![source_effective.clone(), destination_effective.clone()];
            let profile = cx.update(|cx| event_stream.profile_settings(cx));
            let decision = cx.update(|cx| {
                let location = project
                    .read(cx)
                    .visible_worktrees(cx)
                    .next()
                    .map(|w| settings::SettingsLocation {
                        worktree_id: w.read(cx).id(),
                        path: util::rel_path::RelPath::empty(),
                    });
                decide_permission_for_paths_with_profile(
                    Self::NAME,
                    &paths,
                    AgentSettings::get(location, cx),
                    profile.as_ref(),
                )
            });
            if let ToolPermissionDecision::Deny(reason) = decision {
                return Err(reason);
            }

            cx.update(|cx| {
                check_profile_write_scope(
                    Self::NAME,
                    Path::new(&destination_effective),
                    &project,
                    &canonical_roots,
                    profile.as_ref(),
                    task_worktree.as_deref(),
                    cx,
                )
            })
            .map_err(|e| e.to_string())?;

            let mode = profile
                .as_ref()
                .map_or(AgentPermissionMode::Interactive, |p| {
                    p.effective_permission_mode()
                });

            if let Some(profile) = &profile {
                if mode == AgentPermissionMode::Autonomous
                    && (global_source_path.is_some() || global_destination_path.is_some())
                {
                    return Err(format!(
                        "PolicyDenied: Operating on global skills path is outside project write scopes for profile '{}'",
                        profile.name
                    ));
                }
            }

            let symlink_escapes: Vec<(&str, std::path::PathBuf)> =
                project.read_with(cx, |project, cx| {
                    collect_symlink_escapes(
                        project,
                        &source_effective,
                        &destination_effective,
                        &canonical_roots,
                        cx,
                    )
                });

            let source_sensitive = sensitive_settings_kind(
                Path::new(&source_effective),
                &canonical_roots,
                fs.as_ref(),
            )
            .await;
            let dest_sensitive = sensitive_settings_kind(
                Path::new(&destination_effective),
                &canonical_roots,
                fs.as_ref(),
            )
            .await;
            // For Hidden paths, only the destination is mutated (FR-3.2.4: source is read, write is to destination).
            let source_sensitive_for_write = match source_sensitive {
                Some(SensitiveSettingsKind::Hidden) => None,
                other => other,
            };
            let sensitive_kind = dest_sensitive.or(source_sensitive_for_write);

            let dest_in_write_scope = if dest_sensitive.is_some() {
                cx.update(|cx| {
                    is_path_in_profile_write_scope(
                        Self::NAME,
                        Path::new(&destination_effective),
                        &project,
                        &canonical_roots,
                        profile.as_ref(),
                        cx,
                    )
                })
            } else {
                true
            };

            let source_in_write_scope = if source_sensitive_for_write.is_some() {
                cx.update(|cx| {
                    is_path_in_profile_write_scope(
                        Self::NAME,
                        Path::new(&source_effective),
                        &project,
                        &canonical_roots,
                        profile.as_ref(),
                        cx,
                    )
                })
            } else {
                true
            };

            let in_write_scope = dest_in_write_scope && source_in_write_scope;

            if let Some(profile) = &profile {
                if mode == AgentPermissionMode::Autonomous {
                    if !symlink_escapes.is_empty() {
                        return Err(format!(
                            "PolicyDenied: Copying path '{}' escapes project boundaries via symlink (disallowed for autonomous profile '{}')",
                            input.source_path, profile.name
                        ));
                    }
                    if dest_sensitive.is_some() && !dest_in_write_scope {
                        if dest_sensitive == Some(SensitiveSettingsKind::Hidden) {
                            return Err(format!(
                                "PolicyDenied: Editing hidden path '{}' is disallowed for autonomous profile '{}' without explicit write_scope",
                                input.destination_path, profile.name
                            ));
                        }
                        return Err(format!(
                            "PolicyDenied: Accessing sensitive settings is disallowed for autonomous profile '{}' without explicit write_scope",
                            profile.name
                        ));
                    }
                    if source_sensitive_for_write.is_some() && !source_in_write_scope {
                        return Err(format!(
                            "PolicyDenied: Accessing sensitive settings is disallowed for autonomous profile '{}' without explicit write_scope",
                            profile.name
                        ));
                    }
                }
            }

            let sensitive_needs_confirmation = match sensitive_kind {
                Some(SensitiveSettingsKind::Hidden) => !in_write_scope,
                Some(_) => true,
                None => false,
            };

            let needs_confirmation = (mode == AgentPermissionMode::Interactive)
                && (matches!(decision, ToolPermissionDecision::Confirm)
                    || (matches!(decision, ToolPermissionDecision::Allow)
                        && sensitive_needs_confirmation));

            let authorize = if !symlink_escapes.is_empty() {
                // Symlink escape authorization replaces (rather than supplements)
                // the normal tool-permission prompt. The symlink prompt already
                // requires explicit user approval with the canonical target shown,
                // which is strictly more security-relevant than a generic confirm.
                Some(cx.update(|cx| {
                    authorize_symlink_escapes(Self::NAME, &symlink_escapes, &event_stream, cx)
                }))
            } else if needs_confirmation {
                Some(cx.update(|cx| {
                    let src = MarkdownInlineCode(&input.source_path);
                    let dest = MarkdownInlineCode(&input.destination_path);
                    let context = crate::ToolPermissionContext::new(
                        Self::NAME,
                        vec![input.source_path.clone(), input.destination_path.clone()],
                    );
                    let title = format!("Copy {src} to {dest}");
                    authorize_with_sensitive_settings(
                        sensitive_kind,
                        context,
                        &title,
                        &event_stream,
                        cx,
                    )
                }))
            } else {
                None
            };

            if let Some(authorize) = authorize {
                authorize.await.map_err(|e| e.to_string())?;
            }

            if global_source_path.is_some() || global_destination_path.is_some() {
                let source_path = if let Some(global_source_path) = global_source_path {
                    global_source_path
                } else {
                    let (project_path, _) = resolved_source.ok_or_else(|| {
                        format!("Source path {} was not found in the project.", input.source_path)
                    })?;
                    project.read_with(cx, |project, cx| {
                        project.entry_for_path(&project_path, cx).ok_or_else(|| {
                            format!("Source path {} was not found in the project.", input.source_path)
                        })?;
                        project.absolute_path(&project_path, cx).ok_or_else(|| {
                            format!("Source path {} could not be resolved.", input.source_path)
                        })
                    })?
                };

                let destination_path = if let Some(global_destination_path) = global_destination_path
                {
                    global_destination_path
                } else {
                    let (project_path, _) = resolved_destination.ok_or_else(|| {
                        format!(
                            "Destination path {} was outside the project.",
                            input.destination_path
                        )
                    })?;
                    project.read_with(cx, |project, cx| {
                        project.absolute_path(&project_path, cx).ok_or_else(|| {
                            format!(
                                "Destination path {} could not be resolved.",
                                input.destination_path
                            )
                        })
                    })?
                };

                futures::select! {
                    result = fs::copy_recursive(
                        fs.as_ref(),
                        &source_path,
                        &destination_path,
                        fs::CopyOptions::default(),
                    ).fuse() => {
                        result.map_err(|e| format!("Copying {} to {}: {e}", input.source_path, input.destination_path))?;
                    }
                    _ = event_stream.cancelled_by_user().fuse() => {
                        return Err("Copy cancelled by user".to_string());
                    }
                }

                return Ok(format!(
                    "Copied {} to {}",
                    input.source_path, input.destination_path
                ));
            }

            let copy_task = project.update(cx, |project, cx| {
                let Some((source_project_path, _)) = resolved_source else {
                    return Err(format!(
                        "Source path {} was not found in the project.",
                        input.source_path
                    ));
                };
                let Some((destination_project_path, _)) = resolved_destination else {
                    return Err(format!(
                        "Destination path {} was outside the project.",
                        input.destination_path
                    ));
                };
                match project.entry_for_path(&source_project_path, cx) {
                    Some(entity) => Ok(project.copy_entry(entity.id, destination_project_path, cx)),
                    None => Err(format!(
                        "Source path {} was not found in the project.",
                        input.source_path
                    )),
                }
            })?;

            let result = futures::select! {
                result = copy_task.fuse() => result,
                _ = event_stream.cancelled_by_user().fuse() => {
                    return Err("Copy cancelled by user".to_string());
                }
            };
            result.map_err(|e| {
                format!(
                    "Copying {} to {}: {e}",
                    input.source_path, input.destination_path
                )
            })?;
            Ok(format!(
                "Copied {} to {}",
                input.source_path, input.destination_path
            ))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fs::Fs as _;
    use gpui::TestAppContext;
    use project::{FakeFs, Project};
    use serde_json::json;
    use settings::SettingsStore;
    use std::path::PathBuf;
    use util::path;

    fn init_test(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
        });
        cx.update(|cx| {
            let mut settings = AgentSettings::get_global(cx).clone();
            settings.tool_permissions.default = settings::ToolPermissionMode::Allow;
            AgentSettings::override_global(settings, cx);
        });
    }

    #[gpui::test]
    async fn test_copy_path_global_skill_directory_to_project(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/root/project"), json!({})).await;
        let skill_dir = agent_skills::global_skills_dir().join("my-skill");
        fs.insert_tree(&skill_dir, json!({ "SKILL.md": "content" }))
            .await;
        let project = Project::test(fs.clone(), [path!("/root/project").as_ref()], cx).await;
        cx.executor().run_until_parked();

        let tool = Arc::new(CopyPathTool::new(project));
        let input_path = PathBuf::from("~")
            .join(".agents")
            .join("skills")
            .join("my-skill")
            .to_string_lossy()
            .into_owned();

        let (event_stream, mut event_rx) = ToolCallEventStream::test();
        let task = cx.update(|cx| {
            tool.run(
                ToolInput::resolved(CopyPathToolInput {
                    source_path: input_path,
                    destination_path: path!("/root/project/my-skill").to_string(),
                }),
                event_stream,
                cx,
            )
        });

        let auth = event_rx.expect_authorization().await;
        let title = auth
            .tool_call
            .title
            .value()
            .expect("expected authorization title");
        assert!(
            title.contains("agent skills"),
            "Authorization title should mention agent skills, got: {title}",
        );
        assert!(
            auth.options
                .first_option_of_kind(acp::PermissionOptionKind::AllowAlways)
                .is_none(),
            "agent skills prompt must not offer an \"Always allow\" option: {:?}",
            auth.options,
        );
        auth.response
            .send(acp_thread::SelectedPermissionOutcome::new(
                acp::PermissionOptionId::new("allow"),
                acp::PermissionOptionKind::AllowOnce,
            ))
            .expect("authorization response should send");

        let result = task.await;
        assert!(result.is_ok(), "should copy after approval: {result:?}");
        assert!(fs.is_dir(&skill_dir).await);
        assert_eq!(
            fs.load(path!("/root/project/my-skill/SKILL.md").as_ref())
                .await
                .unwrap(),
            "content"
        );
    }

    #[gpui::test]
    async fn test_copy_path_project_directory_to_global_skill_directory(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root/project"),
            json!({ "exported-skill": { "SKILL.md": "content" } }),
        )
        .await;
        let skills_dir = agent_skills::global_skills_dir();
        fs.create_dir(&skills_dir).await.unwrap();
        let project = Project::test(fs.clone(), [path!("/root/project").as_ref()], cx).await;
        cx.executor().run_until_parked();

        let tool = Arc::new(CopyPathTool::new(project));
        let destination_path = PathBuf::from("~")
            .join(".agents")
            .join("skills")
            .join("exported-skill")
            .to_string_lossy()
            .into_owned();

        let (event_stream, mut event_rx) = ToolCallEventStream::test();
        let task = cx.update(|cx| {
            tool.run(
                ToolInput::resolved(CopyPathToolInput {
                    source_path: path!("/root/project/exported-skill").to_string(),
                    destination_path,
                }),
                event_stream,
                cx,
            )
        });

        let auth = event_rx.expect_authorization().await;
        let title = auth
            .tool_call
            .title
            .value()
            .expect("expected authorization title");
        assert!(
            title.contains("agent skills"),
            "Authorization title should mention agent skills, got: {title}",
        );
        assert!(
            auth.options
                .first_option_of_kind(acp::PermissionOptionKind::AllowAlways)
                .is_none(),
            "agent skills prompt must not offer an \"Always allow\" option: {:?}",
            auth.options,
        );
        auth.response
            .send(acp_thread::SelectedPermissionOutcome::new(
                acp::PermissionOptionId::new("allow"),
                acp::PermissionOptionKind::AllowOnce,
            ))
            .expect("authorization response should send");

        let result = task.await;
        assert!(result.is_ok(), "should copy after approval: {result:?}");
        assert!(
            fs.is_dir(path!("/root/project/exported-skill").as_ref())
                .await
        );
        assert_eq!(
            fs.load(skills_dir.join("exported-skill").join("SKILL.md").as_ref())
                .await
                .unwrap(),
            "content"
        );
    }

    #[gpui::test]
    async fn test_copy_path_symlink_escape_source_requests_authorization(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({
                "project": {
                    "src": { "file.txt": "content" }
                },
                "external": {
                    "secret.txt": "SECRET"
                }
            }),
        )
        .await;

        fs.create_symlink(
            path!("/root/project/link_to_external").as_ref(),
            PathBuf::from("../external"),
        )
        .await
        .unwrap();

        let project = Project::test(fs.clone(), [path!("/root/project").as_ref()], cx).await;
        cx.executor().run_until_parked();

        let tool = Arc::new(CopyPathTool::new(project));

        let input = CopyPathToolInput {
            source_path: "project/link_to_external".into(),
            destination_path: "project/external_copy".into(),
        };

        let (event_stream, mut event_rx) = ToolCallEventStream::test();
        let task = cx.update(|cx| tool.run(ToolInput::resolved(input), event_stream, cx));

        let auth = event_rx.expect_authorization().await;
        let title = auth
            .tool_call
            .title
            .value()
            .expect("expected authorization title");
        assert!(
            title.contains("points outside the project")
                || title.contains("symlinks outside project"),
            "Authorization title should mention symlink escape, got: {title}",
        );

        auth.response
            .send(acp_thread::SelectedPermissionOutcome::new(
                acp::PermissionOptionId::new("allow"),
                acp::PermissionOptionKind::AllowOnce,
            ))
            .unwrap();

        let result = task.await;
        assert!(result.is_ok(), "should succeed after approval: {result:?}");
    }

    #[gpui::test]
    async fn test_copy_path_symlink_escape_denied(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({
                "project": {
                    "src": { "file.txt": "content" }
                },
                "external": {
                    "secret.txt": "SECRET"
                }
            }),
        )
        .await;

        fs.create_symlink(
            path!("/root/project/link_to_external").as_ref(),
            PathBuf::from("../external"),
        )
        .await
        .unwrap();

        let project = Project::test(fs.clone(), [path!("/root/project").as_ref()], cx).await;
        cx.executor().run_until_parked();

        let tool = Arc::new(CopyPathTool::new(project));

        let input = CopyPathToolInput {
            source_path: "project/link_to_external".into(),
            destination_path: "project/external_copy".into(),
        };

        let (event_stream, mut event_rx) = ToolCallEventStream::test();
        let task = cx.update(|cx| tool.run(ToolInput::resolved(input), event_stream, cx));

        let auth = event_rx.expect_authorization().await;
        drop(auth);

        let result = task.await;
        assert!(result.is_err(), "should fail when denied");
    }

    #[gpui::test]
    async fn test_copy_path_symlink_escape_confirm_requires_single_approval(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        cx.update(|cx| {
            let mut settings = AgentSettings::get_global(cx).clone();
            settings.tool_permissions.default = settings::ToolPermissionMode::Confirm;
            AgentSettings::override_global(settings, cx);
        });

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({
                "project": {
                    "src": { "file.txt": "content" }
                },
                "external": {
                    "secret.txt": "SECRET"
                }
            }),
        )
        .await;

        fs.create_symlink(
            path!("/root/project/link_to_external").as_ref(),
            PathBuf::from("../external"),
        )
        .await
        .unwrap();

        let project = Project::test(fs.clone(), [path!("/root/project").as_ref()], cx).await;
        cx.executor().run_until_parked();

        let tool = Arc::new(CopyPathTool::new(project));

        let input = CopyPathToolInput {
            source_path: "project/link_to_external".into(),
            destination_path: "project/external_copy".into(),
        };

        let (event_stream, mut event_rx) = ToolCallEventStream::test();
        let task = cx.update(|cx| tool.run(ToolInput::resolved(input), event_stream, cx));

        let auth = event_rx.expect_authorization().await;
        let title = auth
            .tool_call
            .title
            .value()
            .expect("expected authorization title");
        assert!(
            title.contains("points outside the project")
                || title.contains("symlinks outside project"),
            "Authorization title should mention symlink escape, got: {title}",
        );

        auth.response
            .send(acp_thread::SelectedPermissionOutcome::new(
                acp::PermissionOptionId::new("allow"),
                acp::PermissionOptionKind::AllowOnce,
            ))
            .unwrap();

        assert!(
            !matches!(
                event_rx.try_recv(),
                Ok(Ok(crate::ThreadEvent::ToolCallAuthorization(_)))
            ),
            "Expected a single authorization prompt",
        );

        let result = task.await;
        assert!(
            result.is_ok(),
            "Tool should succeed after one authorization: {result:?}"
        );
    }

    #[gpui::test]
    async fn test_copy_path_symlink_escape_honors_deny_policy(cx: &mut TestAppContext) {
        init_test(cx);
        cx.update(|cx| {
            let mut settings = AgentSettings::get_global(cx).clone();
            settings.tool_permissions.tools.insert(
                "copy_path".into(),
                agent_settings::ToolRules {
                    default: Some(settings::ToolPermissionMode::Deny),
                    ..Default::default()
                },
            );
            AgentSettings::override_global(settings, cx);
        });

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({
                "project": {
                    "src": { "file.txt": "content" }
                },
                "external": {
                    "secret.txt": "SECRET"
                }
            }),
        )
        .await;

        fs.create_symlink(
            path!("/root/project/link_to_external").as_ref(),
            PathBuf::from("../external"),
        )
        .await
        .unwrap();

        let project = Project::test(fs.clone(), [path!("/root/project").as_ref()], cx).await;
        cx.executor().run_until_parked();

        let tool = Arc::new(CopyPathTool::new(project));

        let input = CopyPathToolInput {
            source_path: "project/link_to_external".into(),
            destination_path: "project/external_copy".into(),
        };

        let (event_stream, mut event_rx) = ToolCallEventStream::test();
        let result = cx
            .update(|cx| tool.run(ToolInput::resolved(input), event_stream, cx))
            .await;

        assert!(result.is_err(), "Tool should fail when policy denies");
        assert!(
            !matches!(
                event_rx.try_recv(),
                Ok(Ok(crate::ThreadEvent::ToolCallAuthorization(_)))
            ),
            "Deny policy should not emit symlink authorization prompt",
        );
    }

    #[gpui::test]
    async fn test_copy_path_interactive_confirm_prompts_for_ordinary_path(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({
                "project": {
                    "src": { "foo.txt": "hello" }
                }
            }),
        )
        .await;

        let project = Project::test(fs.clone(), [path!("/root/project").as_ref()], cx).await;
        cx.executor().run_until_parked();

        let profile_id = agent_settings::AgentProfileId("interactive_confirm".into());
        let mut tools = collections::HashMap::default();
        tools.insert(
            Arc::from("copy_path"),
            agent_settings::ToolRules {
                default: Some(settings::ToolPermissionMode::Confirm),
                always_allow: vec![],
                always_deny: vec![],
                always_confirm: vec![],
                write_scopes: None,
                invalid_patterns: vec![],
            },
        );
        let profile = agent_settings::AgentProfileSettings {
            name: "interactive_confirm".into(),
            origin: Default::default(),
            tools: collections::IndexMap::default(),
            enable_all_context_servers: false,
            context_servers: collections::IndexMap::default(),
            default_model: None,
            custom_prompt_path: None,
            system_prompt_template: None,
            description: None,
            skills: None,
            delegation: None,
            tool_permissions: Some(agent_settings::ToolPermissions {
                default: settings::ToolPermissionMode::Confirm,
                tools,
            }),
            permission_mode: Some(AgentPermissionMode::Interactive),
            terminal_wrapper_command: None,
            task_isolation: agent_settings::TaskIsolation::default(),
            task_worktree_language_servers: None,
            task_worktree_repo: None,
            working_dir: None,
            private_files_exceptions: Vec::new(),
        };

        cx.update(|cx| {
            let mut settings = AgentSettings::get_global(cx).clone();
            settings.profiles.insert(profile_id.clone(), profile);
            AgentSettings::override_global(settings, cx);
        });

        let tool = Arc::new(CopyPathTool::new(project));
        let input = CopyPathToolInput {
            source_path: "project/src/foo.txt".into(),
            destination_path: "project/src/bar.txt".into(),
        };

        let (event_stream, mut event_rx) = ToolCallEventStream::test_with_profile(profile_id);
        let task = cx.update(|cx| tool.run(ToolInput::resolved(input), event_stream, cx));

        let auth = event_rx.expect_authorization().await;
        auth.response
            .send(acp_thread::SelectedPermissionOutcome::new(
                acp::PermissionOptionId::new("allow"),
                acp::PermissionOptionKind::AllowOnce,
            ))
            .unwrap();

        let result = task.await;
        assert!(
            result.is_ok(),
            "Tool should succeed after user confirms: {:?}",
            result
        );
    }

    #[gpui::test]
    async fn test_copy_path_in_isolated_task_worktree(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/host-main"),
            json!({ "host_only.rs": "fn main() {}" }),
        )
        .await;
        fs.insert_tree(
            path!("/task-worktree"),
            json!({ "src": { "foo.txt": "hello" } }),
        )
        .await;

        let project = Project::test(fs.clone(), [path!("/host-main").as_ref()], cx).await;
        let (task_worktree, _) = project
            .update(cx, |p, cx| {
                p.find_or_create_worktree(path!("/task-worktree"), false, cx)
            })
            .await
            .unwrap();
        let _ = task_worktree
            .read_with(cx, |w, _| w.as_local().unwrap().scan_complete())
            .await;
        cx.executor().run_until_parked();

        let tool = Arc::new(CopyPathTool::new(project));
        let (event_stream, _rx) =
            ToolCallEventStream::test_with_task_worktree(PathBuf::from(path!("/task-worktree")));
        let input = CopyPathToolInput {
            source_path: "src/foo.txt".into(),
            destination_path: "src/bar.txt".into(),
        };
        let result = cx
            .update(|cx| {
                tool.run(ToolInput::resolved(input), event_stream, cx)
            })
            .await;

        assert!(
            result.is_ok(),
            "copy_path should operate inside the task worktree: {result:?}"
        );
        assert_eq!(
            fs.load(path!("/task-worktree/src/bar.txt").as_ref())
                .await
                .unwrap(),
            "hello"
        );
        assert_eq!(
            fs.load(path!("/task-worktree/src/foo.txt").as_ref())
                .await
                .unwrap(),
            "hello"
        );
    }
}
