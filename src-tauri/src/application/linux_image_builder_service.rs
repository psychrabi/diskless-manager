use crate::{
    application::{image_service::ImageService, linux_image_operations::ProgressReporter},
    core::image::{CreateImageRequest, Image, ImageFormat},
    infrastructure::linux_image_progress::{LinuxImageStep, WorkerProgress, WorkerProgressParser},
};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::{ffi::OsString, path::Path, process::Stdio};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
    process::Command,
};

const EXECUTABLE: &str = "/usr/bin/diskless-manager";
/// Helper output kept per pipe for results and error messages.
const MAX_RETAINED_OUTPUT: usize = 64 * 1024;

#[derive(Clone)]
pub struct LinuxImageBuilderService {
    images: ImageService,
    /// Program and leading arguments of the privileged helper.
    helper: Vec<OsString>,
}

#[derive(Serialize)]
pub struct LinuxImageAccount {
    pub username: String,
    pub password: String,
    pub sudo_user: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct LinuxImagePreflight {
    pub distro: String,
    pub minimum_size_gb: u64,
}

impl LinuxImageBuilderService {
    pub fn new(images: ImageService) -> Self {
        Self {
            images,
            helper: ["sudo", "-n", EXECUTABLE, "internal-linux-image"]
                .map(OsString::from)
                .to_vec(),
        }
    }

    fn helper_command<const N: usize>(&self, arguments: [String; N]) -> Command {
        let mut command = Command::new(&self.helper[0]);
        command.args(&self.helper[1..]).args(arguments);
        command
    }

    /// Inspect the supported live-ISO layout without creating or modifying a ZVOL.
    pub async fn preflight(&self, iso: &Path, size_gb: u64) -> Result<LinuxImagePreflight> {
        if !iso.is_absolute() {
            bail!("installer ISO path must be absolute");
        }
        if size_gb < 20 {
            bail!("Linux boot images must be at least 20 GiB");
        }
        let size = size_gb.to_string();
        let output = run_helper(
            self.helper_command([
                "--check".to_owned(),
                "--iso".to_owned(),
                iso.display().to_string(),
                "--size-gb".to_owned(),
                size,
            ]),
            None,
            |_| {},
        )
        .await?;
        serde_json::from_slice(&output)
            .context("Linux image helper returned invalid preflight data")
    }

    /// Create a private catalog draft, build it, then publish only after the
    /// helper has completed every filesystem, initramfs, and UEFI step.
    pub async fn build(
        &self,
        iso: &Path,
        name: String,
        size_gb: u64,
        account: LinuxImageAccount,
        progress: &ProgressReporter,
    ) -> Result<Image> {
        if !iso.is_absolute() {
            bail!("installer ISO path must be absolute");
        }
        if size_gb < 20 {
            bail!("Linux boot images must be at least 20 GiB");
        }
        validate_linux_image_account(&account.username, &account.password)?;
        progress.report(LinuxImageStep::CreatingImage, None);
        let draft = self
            .images
            .create_draft(CreateImageRequest {
                name,
                os_type: "linux".into(),
                size_gb,
                format: Some(ImageFormat::Raw.to_string()),
                description: Some("Linux iSCSI boot image build in progress".into()),
            })
            .await?;
        let account_settings = serde_json::to_vec(&account)?;
        let result = run_helper(
            self.helper_command([
                "--build".to_owned(),
                "--iso".to_owned(),
                iso.display().to_string(),
                "--volume".to_owned(),
                draft.name.clone(),
            ]),
            Some(account_settings),
            |update| progress.report(update.step, update.percent),
        )
        .await;
        if let Err(error) = result {
            return match self.images.fail_draft(&draft.id).await {
                Ok(_) => Err(error).context(
                    "Linux image build failed; the partial image remains visible for deletion",
                ),
                Err(persist_error) => Err(error).context(format!(
                    "failed to mark incomplete image '{}' as failed: {persist_error:#}",
                    draft.name
                )),
            };
        }
        progress.report(LinuxImageStep::PublishingImage, None);
        match self
            .images
            .publish_draft(
                &draft.id,
                "Built as a generic iBFT-aware Linux iSCSI image".into(),
            )
            .await
        {
            Ok(image) => Ok(image),
            Err(error) => match self.images.fail_draft(&draft.id).await {
                Ok(_) => Err(error).context(
                    "Linux image was built, but catalog publishing failed; the image is marked failed",
                ),
                Err(mark_error) => Err(error).context(format!(
                    "Linux image was built, catalog publishing failed, and the image could not be marked failed: {mark_error:#}"
                )),
            },
        }
    }
}

pub fn validate_linux_image_account(username: &str, password: &str) -> Result<()> {
    anyhow::ensure!(
        (1..=32).contains(&username.len())
            && username
                .as_bytes()
                .first()
                .is_some_and(|character| character.is_ascii_lowercase() || *character == b'_')
            && username.bytes().all(|character| {
                character.is_ascii_lowercase()
                    || character.is_ascii_digit()
                    || matches!(character, b'_' | b'-')
            }),
        "username must start with a lowercase letter or underscore and contain only lowercase letters, digits, underscores, or hyphens"
    );
    anyhow::ensure!(
        username != "root",
        "root cannot be selected as the Linux image user"
    );
    anyhow::ensure!(
        !password.is_empty() && password.len() <= 256 && !password.chars().any(char::is_control),
        "password must contain 1 to 256 non-control characters"
    );
    Ok(())
}

/// Run the helper to its end, reporting its progress records as they arrive.
/// Both output pipes are read all the time, so neither can fill up and stop it.
async fn run_helper(
    mut command: Command,
    stdin: Option<Vec<u8>>,
    mut on_progress: impl FnMut(WorkerProgress),
) -> Result<Vec<u8>> {
    let mut child = command
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("start privileged Linux image builder")?;
    let child_stdin = child.stdin.take();
    let child_stdout = child
        .stdout
        .take()
        .context("Linux image helper stdout unavailable")?;
    let child_stderr = child
        .stderr
        .take()
        .context("Linux image helper stderr unavailable")?;

    let send_input = async move {
        if let (Some(mut pipe), Some(mut input)) = (child_stdin, stdin) {
            let result = pipe.write_all(&input).await;
            input.fill(0);
            result?;
        }
        Ok::<_, std::io::Error>(())
    };
    let mut parser = WorkerProgressParser::default();
    let (sent, stdout, stderr) = tokio::join!(
        send_input,
        read_tail(child_stdout, |chunk| parser.push(chunk, &mut on_progress)),
        read_tail(child_stderr, |_| {}),
    );
    // Reap the helper before reporting any pipe error: the caller's lock must
    // cover it for as long as it can change the image.
    let status = child
        .wait()
        .await
        .context("wait for privileged Linux image builder")?;
    if !status.success() {
        let stderr = stderr.unwrap_or_default();
        let stderr = String::from_utf8_lossy(&stderr).trim().to_owned();
        let message = if stderr.is_empty() {
            format!("privileged Linux image builder failed ({status})")
        } else if stderr.to_ascii_lowercase().contains("password is required") {
            "privileged access is not configured; run Privileged Access setup in the app using the server's pkexec prompt".to_owned()
        } else {
            format!("privileged Linux image builder failed: {stderr}")
        };
        bail!("{message}");
    }
    sent.context("send Linux image account settings")?;
    stderr.context("read Linux image helper errors")?;
    stdout.context("read Linux image helper output")
}

/// The one line of a helper's output that says what went wrong. The rest, such
/// as package tool output, belongs in the server log.
pub fn failure_reason(error: &anyhow::Error) -> String {
    let cause = error.root_cause().to_string();
    let line = cause
        .lines()
        .map(str::trim)
        .rfind(|line| !line.is_empty() && !line.starts_with("private Linux image worker failed"))
        .unwrap_or("the builder gave no reason");
    line.trim_start_matches("privileged Linux image builder failed: ")
        .chars()
        .take(300)
        .collect()
}

/// Read to the end, keeping only the last bytes: that is where a failing
/// command explains itself, and package tools can print without limit.
async fn read_tail(
    mut pipe: impl AsyncRead + Unpin,
    mut on_chunk: impl FnMut(&[u8]),
) -> std::io::Result<Vec<u8>> {
    let mut tail = Vec::new();
    let mut buffer = vec![0u8; 8192];
    loop {
        let read = pipe.read(&mut buffer).await?;
        if read == 0 {
            return Ok(tail);
        }
        on_chunk(&buffer[..read]);
        tail.extend_from_slice(&buffer[..read]);
        let excess = tail.len().saturating_sub(MAX_RETAINED_OUTPUT);
        tail.drain(..excess);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        application::{
            image_service::publication_tests::FakeZfs,
            linux_image_operations::{LinuxImageOperations, OperationKind, OperationState},
        },
        persistence::repositories::image::ImageRepository,
    };
    use std::{sync::Arc, time::Duration};

    fn script(body: &str) -> Command {
        let mut command = Command::new("sh");
        command.args(["-c", body]);
        command
    }

    fn record(step: &str, percent: &str) -> String {
        format!(
            r#"printf '\n@@diskless-image-progress@@ {{"step":"{step}","percent":{percent}}}\n';"#
        )
    }

    #[tokio::test]
    async fn a_failed_build_names_its_cause_without_the_tool_output() {
        let body = "echo 'Setting up grub'; echo 'Get:1 http://archive' >&2; \
                    echo 'copy live root filesystem: rsync failed (exit status: 11)' >&2; \
                    echo 'private Linux image worker failed (exit status: 1)' >&2; exit 1";
        let error = run_helper(script(body), None, |_| {}).await.unwrap_err();
        assert_eq!(
            failure_reason(&error.context("Linux image build failed")),
            "copy live root filesystem: rsync failed (exit status: 11)"
        );
    }

    #[tokio::test]
    async fn large_output_on_both_pipes_neither_blocks_nor_accumulates() {
        let noise = "head -c 2000000 /dev/zero | tr '\\0' x";
        let body = format!(
            "cat >/dev/null; {noise} >&2; {noise}; {} {noise} >&2; {noise}; {}",
            record("copying_files", "41"),
            record("finishing", "null"),
        );
        let mut steps = Vec::new();
        let output = tokio::time::timeout(
            Duration::from_secs(60),
            run_helper(script(&body), Some(vec![b'a'; 500_000]), |progress| {
                steps.push((progress.step, progress.percent));
            }),
        )
        .await
        .expect("helper must not deadlock")
        .unwrap();
        assert_eq!(
            steps,
            [
                (LinuxImageStep::CopyingFiles, Some(41)),
                (LinuxImageStep::Finishing, None)
            ]
        );
        assert!(output.len() <= MAX_RETAINED_OUTPUT);
    }

    #[tokio::test]
    async fn failures_keep_the_last_error_output() {
        for (body, expected) in [
            (
                "head -c 2000000 /dev/zero | tr '\\0' x >&2; echo 'no space left' >&2; exit 1",
                "no space left",
            ),
            (
                "echo 'sudo: a password is required' >&2; exit 1",
                "privileged access is not configured",
            ),
            (
                "exit 3",
                "privileged Linux image builder failed (exit status: 3)",
            ),
        ] {
            let error = run_helper(script(body), Some(b"{}".to_vec()), |_| {})
                .await
                .unwrap_err()
                .to_string();
            assert!(error.contains(expected));
            assert!(error.len() <= MAX_RETAINED_OUTPUT + 100);
        }
    }

    async fn run_build(body: &str) -> (LinuxImageOperations, Result<Image>, ImageService) {
        let pool = crate::test_support::migrated_memory_pool().await;
        let images =
            ImageService::with_backend(ImageRepository::new(pool), Arc::new(FakeZfs::default()));
        let service = LinuxImageBuilderService {
            images: images.clone(),
            helper: vec!["sh".into(), "-c".into(), body.into()],
        };
        let operations = LinuxImageOperations::default();
        let running = operations
            .begin(uuid::Uuid::new_v4(), OperationKind::Build, None)
            .unwrap();
        let result = service
            .build(
                Path::new("/isos/linux.iso"),
                "lab".into(),
                20,
                LinuxImageAccount {
                    username: "lab".into(),
                    password: "hunter2-secret".into(),
                    sudo_user: true,
                },
                &running.reporter(),
            )
            .await;
        running.finish(result.as_ref().err().map(ToString::to_string));
        (operations, result, images)
    }

    #[tokio::test]
    async fn a_build_reports_helper_steps_and_then_publishes() {
        let body = format!(
            "cat >/dev/null; {} {}",
            record("copying_files", "80"),
            record("finishing", "null")
        );
        let (operations, result, _) = run_build(&body).await;
        assert_eq!(result.unwrap().status, "ready");
        let operation = operations.list().remove(0);
        assert_eq!(operation.state, OperationState::Completed);
        assert_eq!(operation.step, LinuxImageStep::PublishingImage);
    }

    #[tokio::test]
    async fn a_failed_build_keeps_its_step_and_never_shows_the_password() {
        let body = format!(
            "cat >/dev/null; {} echo broken >&2; exit 1",
            record("copying_files", "80")
        );
        let (operations, result, images) = run_build(&body).await;
        assert!(result.is_err());
        assert_eq!(images.list().await.unwrap()[0].status, "failed");
        let operation = operations.list().remove(0);
        assert_eq!(operation.state, OperationState::Failed);
        assert_eq!(operation.step, LinuxImageStep::CopyingFiles);
        assert_eq!(operation.percent, Some(80));
        assert!(operation
            .error
            .as_deref()
            .unwrap()
            .contains("image build failed"));
        assert!(!serde_json::to_string(&operation)
            .unwrap()
            .contains("hunter2-secret"));
    }

    #[tokio::test]
    async fn preflight_data_is_read_from_plain_helper_output() {
        let pool = crate::test_support::migrated_memory_pool().await;
        let service = LinuxImageBuilderService {
            images: ImageService::with_backend(
                ImageRepository::new(pool),
                Arc::new(FakeZfs::default()),
            ),
            helper: vec![
                "sh".into(),
                "-c".into(),
                r#"echo '{"distro":"ubuntu","minimum_size_gb":20}'"#.into(),
            ],
        };
        let result = service
            .preflight(Path::new("/isos/linux.iso"), 20)
            .await
            .unwrap();
        assert_eq!(
            (result.distro.as_str(), result.minimum_size_gb),
            ("ubuntu", 20)
        );
    }
}
