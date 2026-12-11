//! Shared-service handling for guarded remote branch pushes.

use super::*;

impl ClientSession {
    pub(super) fn continue_branch_task_merge(
        &mut self,
        task_id: &str,
        repository_name: &str,
    ) -> Result<(), ServiceError> {
        self.finish_branch_task_merge(task_id, repository_name, false)
    }

    pub(super) fn abort_branch_task_merge(
        &mut self,
        task_id: &str,
        repository_name: &str,
    ) -> Result<(), ServiceError> {
        self.finish_branch_task_merge(task_id, repository_name, true)
    }

    fn finish_branch_task_merge(
        &mut self,
        task_id: &str,
        repository_name: &str,
        abort: bool,
    ) -> Result<(), ServiceError> {
        if self.bootstrap.fixture_mode {
            return Err(ServiceError {
                code: ServiceErrorCode::ActionUnavailable,
                message: "Fixture sessions cannot change real Superworkspace Git state.".to_owned(),
                retryable: false,
            });
        }
        let state_directory =
            self.bootstrap
                .state_directory
                .as_deref()
                .ok_or_else(|| ServiceError {
                    code: ServiceErrorCode::ActionUnavailable,
                    message: "Vapor state storage is not configured for this session.".to_owned(),
                    retryable: false,
                })?;
        let (root, git) = resolve_superworkspace_repository(repository_name)?;
        let link = vapor_core::git_workspace::read_saved_task_merge_link(
            state_directory,
            task_id,
            repository_name,
        )
        .map_err(|message| ServiceError {
            code: ServiceErrorCode::InvalidRequest,
            message,
            retryable: false,
        })?
        .ok_or_else(|| {
            invalid_client_action_request(
                "That repository has no saved branch-task merge to continue or abort.",
            )
        })?;
        let operation = if abort {
            vapor_core::git_workspace::abort_saved_task_merge(&git, &root, task_id, &link)
        } else {
            vapor_core::git_workspace::continue_saved_task_merge(&git, &root, task_id, &link)
        };
        operation.map_err(|message| ServiceError {
            code: ServiceErrorCode::InvalidRequest,
            message,
            retryable: false,
        })
    }

    pub(super) fn start_branch_push_preview(
        &mut self,
        repository_name: String,
        remote: String,
        destination_branch: String,
    ) -> Result<(), ServiceError> {
        if self.bootstrap.fixture_mode {
            return Err(ServiceError {
                code: ServiceErrorCode::ActionUnavailable,
                message: "Fixture sessions cannot inspect real Git remotes.".to_owned(),
                retryable: false,
            });
        }
        if repository_name.trim().is_empty()
            || repository_name.len() > 128
            || remote.trim().is_empty()
            || remote.len() > 1024
            || destination_branch.trim().is_empty()
            || destination_branch.len() > 1024
        {
            return Err(invalid_client_action_request(
                "Choose a valid repository, remote, and destination branch.",
            ));
        }
        let (root, git) = resolve_superworkspace_repository(&repository_name)?;
        self.pending_git_push_preview = None;
        self.superworkspace_git_push_preview = None;
        self.spawn_background_operation(
            BackgroundOperationSpec {
                domain: "studio-workspace",
                action: "workspace.preview-branch-push",
                thread_prefix: "vapor-git-push-preview",
                failure_label: "Git push preview",
                composition_id: None,
                phase: OperationPhase::Resolving,
            },
            move |_| {
                GitPushOperationResult::Preview(vapor_core::git_push::preview_push(
                    &git,
                    repository_name,
                    &root,
                    &remote,
                    &destination_branch,
                ))
            },
            |result| match result {
                GitPushOperationResult::Preview(Ok(preview)) => Ok(format!(
                    "Push preview ready: {} commit(s) for {}.",
                    preview.commits_to_send.len(),
                    preview.destination_ref
                )),
                GitPushOperationResult::Preview(Err(error)) => Err(error.clone()),
                GitPushOperationResult::Confirm(_) => {
                    Err("Git push preview returned an invalid result.".to_owned())
                }
            },
            |id, result| {
                BackgroundOperationMessage::CompleteGitPush(Box::new(GitPushOperationCompletion {
                    id,
                    result,
                }))
            },
        )
    }

    pub(super) fn start_branch_push_confirmation(
        &mut self,
        repository_name: String,
        remote: String,
        destination_branch: String,
        confirmation_token: String,
    ) -> Result<(), ServiceError> {
        if self.bootstrap.fixture_mode {
            return Err(ServiceError {
                code: ServiceErrorCode::ActionUnavailable,
                message: "Fixture sessions cannot push to real Git remotes.".to_owned(),
                retryable: false,
            });
        }
        let preview = self.pending_git_push_preview.as_ref().ok_or_else(|| {
            invalid_client_action_request("Request and review a push preview before confirming.")
        })?;
        if preview.repository_name != repository_name
            || preview.remote != remote
            || preview.destination_branch != destination_branch
            || preview.confirmation_token != confirmation_token
        {
            return Err(invalid_client_action_request(
                "The confirmation does not match the current push preview. Request a fresh preview.",
            ));
        }
        let preview = preview.clone();
        let (root, git) = resolve_superworkspace_repository(&repository_name)?;
        if preview.repository_root() != root.as_path() {
            return Err(invalid_client_action_request(
                "The registered repository location changed after preview; request a fresh preview.",
            ));
        }
        self.spawn_background_operation(
            BackgroundOperationSpec {
                domain: "studio-workspace",
                action: "workspace.confirm-branch-push",
                thread_prefix: "vapor-git-push-confirm",
                failure_label: "Git branch push",
                composition_id: None,
                phase: OperationPhase::Publishing,
            },
            move |_| {
                GitPushOperationResult::Confirm(vapor_core::git_push::confirm_push(
                    &git,
                    &preview,
                    &confirmation_token,
                ))
            },
            |result| match result {
                GitPushOperationResult::Confirm(Ok(true)) => {
                    Ok("The reviewed branch update was pushed.".to_owned())
                }
                GitPushOperationResult::Confirm(Ok(false)) => Ok(
                    "The remote branch already matches the local branch; nothing was pushed."
                        .to_owned(),
                ),
                GitPushOperationResult::Confirm(Err(error)) => Err(error.clone()),
                GitPushOperationResult::Preview(_) => {
                    Err("Git push confirmation returned an invalid result.".to_owned())
                }
            },
            |id, result| {
                BackgroundOperationMessage::CompleteGitPush(Box::new(GitPushOperationCompletion {
                    id,
                    result,
                }))
            },
        )
    }

    pub(super) fn apply_git_push_completion(&mut self, completion: GitPushOperationCompletion) {
        let Some(active) = self
            .operation_registry
            .get(&completion.id)
            .map(|operation| operation.summary.clone())
        else {
            return;
        };
        let action = active.action.clone();
        let (status, message) = match &completion.result {
            GitPushOperationResult::Preview(Ok(preview)) => {
                self.pending_git_push_preview = Some(preview.clone());
                self.superworkspace_git_push_preview =
                    Some(vapor_client_protocol::GitPushPreviewSnapshot {
                        repository_name: preview.repository_name.clone(),
                        source_branch: preview.source_branch.clone(),
                        source_commit: preview.source_commit.clone(),
                        remote: preview.remote.clone(),
                        destination_branch: preview.destination_branch.clone(),
                        destination_ref: preview.destination_ref.clone(),
                        remote_commit: preview.remote_commit.clone(),
                        commits_to_send: preview.commits_to_send.clone(),
                        has_local_changes: preview.has_local_changes,
                        confirmation_token: preview.confirmation_token.clone(),
                    });
                (
                    OperationStatus::Succeeded,
                    Some(format!(
                        "Push preview ready: {} commit(s) for {}.",
                        preview.commits_to_send.len(),
                        preview.destination_ref
                    )),
                )
            }
            GitPushOperationResult::Preview(Err(error)) => {
                self.pending_git_push_preview = None;
                self.superworkspace_git_push_preview = None;
                (
                    OperationStatus::Failed {
                        message: error.clone(),
                    },
                    Some(error.clone()),
                )
            }
            GitPushOperationResult::Confirm(Ok(true)) => {
                self.pending_git_push_preview = None;
                self.superworkspace_git_push_preview = None;
                (
                    OperationStatus::Succeeded,
                    Some("The reviewed branch update was pushed.".to_owned()),
                )
            }
            GitPushOperationResult::Confirm(Ok(false)) => {
                self.pending_git_push_preview = None;
                self.superworkspace_git_push_preview = None;
                (
                    OperationStatus::Succeeded,
                    Some(
                        "The remote branch already matches the local branch; nothing was pushed."
                            .to_owned(),
                    ),
                )
            }
            GitPushOperationResult::Confirm(Err(error)) => {
                self.pending_git_push_preview = None;
                self.superworkspace_git_push_preview = None;
                (
                    OperationStatus::Failed {
                        message: error.clone(),
                    },
                    Some(error.clone()),
                )
            }
        };
        self.finish_operation(&completion.id, status.clone());
        self.revision.0 = self.revision.0.saturating_add(1);
        self.operation_events
            .push_back(ClientEvent::OperationChanged(OperationEvent {
                revision: self.revision,
                id: completion.id,
                composition_id: None,
                action,
                phase: OperationPhase::Complete,
                status,
                progress: None,
                message,
            }));
    }
}
