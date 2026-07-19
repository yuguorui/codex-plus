use crate::config::Config;
use crate::exec::ExecCapturePolicy;
use crate::exec::ExecExpiration;
use crate::function_tool::FunctionCallError;
use crate::sandboxing::ExecOptions;
use crate::sandboxing::ExecRequest;
use crate::sandboxing::execute_env;
use crate::session::turn_context::TurnEnvironment;
use crate::tools::handlers::file_read::FILE_READ_IMAGE_RESIZE_LIMITS;
use crate::tools::handlers::file_read::MAX_READ_IMAGES_PER_RESULT;
use codex_async_utils::OrCancelExt;
use codex_protocol::error::CodexErrorDetails;
use codex_protocol::error::SandboxErr;
use codex_protocol::models::DEFAULT_IMAGE_DETAIL;
use codex_protocol::models::FunctionCallOutputContentItem;
use codex_protocol::models::ImageReference;
use codex_protocol::models::PermissionProfile;
use codex_protocol::permissions::FileSystemAccessMode;
use codex_protocol::permissions::FileSystemPath;
use codex_protocol::permissions::FileSystemSandboxEntry;
use codex_protocol::permissions::FileSystemSandboxPolicy;
use codex_protocol::permissions::FileSystemSpecialPath;
use codex_protocol::permissions::NetworkSandboxPolicy;
use codex_protocol::sandbox::SandboxOverride;
use codex_protocol::sandbox::effective_windows_sandbox_type;
use codex_sandboxing::SandboxCommand;
use codex_sandboxing::SandboxExecutables;
use codex_sandboxing::SandboxManager;
use codex_sandboxing::SandboxNetwork;
use codex_sandboxing::SandboxSelection;
use codex_sandboxing::SandboxTransformRequest;
use codex_sandboxing::SandboxType;
use codex_sandboxing::SandboxablePreference;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_image::PromptImageMode;
use codex_utils_image::load_for_prompt_bytes;
use codex_utils_path_uri::PathUri;
use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

pub(super) const PDF_MAX_PAGES_PER_READ: usize = MAX_READ_IMAGES_PER_RESULT;
pub(super) const PDF_MAX_EXTRACT_SIZE: u64 = 100 * 1024 * 1024;
const PDF_INLINE_PAGE_LIMIT: usize = MAX_READ_IMAGES_PER_RESULT;
const PDF_RENDER_TIMEOUT: Duration = Duration::from_secs(120);
const PDF_INFO_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_PDF_PAGE_IMAGE_BYTES: usize = 3_750_000;
const MAX_PDF_IMAGES_TOTAL_BYTES: usize = 20_000_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct PdfPageRange {
    pub first: usize,
    pub last: usize,
}

pub(super) struct PdfReadOutput {
    pub content: Vec<FunctionCallOutputContentItem>,
    pub event_summary: String,
}

enum PdfCommandRunner<'a> {
    Unsandboxed {
        cancellation_token: CancellationToken,
    },
    Sandboxed {
        manager: SandboxManager,
        selection: SandboxSelection,
        permissions: PermissionProfile,
        temp_dir_uri: PathUri,
        temp_dir_abs: AbsolutePathBuf,
        sandbox_exe: Option<&'a PathBuf>,
        use_legacy_landlock: bool,
        windows_sandbox_level: codex_protocol::config_types::WindowsSandboxLevel,
        cancellation_token: CancellationToken,
    },
}

struct PdfCommandResult {
    exit_code: i32,
    stdout: String,
    stderr: String,
}

pub(super) fn parse_pdf_page_range(pages: &str) -> Result<PdfPageRange, FunctionCallError> {
    let pages = pages.trim();
    let invalid = || {
        FunctionCallError::RespondToModel(format!(
            "Invalid pages parameter: `{pages}`. Use formats like `1-4` or `3`. Pages are 1-indexed."
        ))
    };
    let (first, last) = match pages.split_once('-') {
        Some((_, "")) => return Err(page_limit_error(pages)),
        Some((first, last)) if !last.contains('-') => (
            first.parse::<usize>().map_err(|_| invalid())?,
            last.parse::<usize>().map_err(|_| invalid())?,
        ),
        Some(_) => return Err(invalid()),
        None => {
            let page = pages.parse::<usize>().map_err(|_| invalid())?;
            (page, page)
        }
    };
    if first == 0 || last < first {
        return Err(invalid());
    }
    if last.saturating_sub(first).saturating_add(1) > PDF_MAX_PAGES_PER_READ {
        return Err(page_limit_error(pages));
    }
    Ok(PdfPageRange { first, last })
}

fn page_limit_error(pages: &str) -> FunctionCallError {
    FunctionCallError::RespondToModel(format!(
        "Page range `{pages}` exceeds maximum of {PDF_MAX_PAGES_PER_READ} pages per request. Please use a smaller range."
    ))
}

#[cfg(test)]
pub(super) async fn render_pdf_pages(
    pdf_bytes: Vec<u8>,
    source_path: &str,
    pages: Option<PdfPageRange>,
) -> Result<PdfReadOutput, FunctionCallError> {
    let runner = PdfCommandRunner::Unsandboxed {
        cancellation_token: CancellationToken::new(),
    };
    render_pdf_pages_with_runner(
        pdf_bytes,
        source_path,
        pages,
        &runner,
        /*temp_dir*/ None,
    )
    .await
}

pub(super) async fn render_pdf_pages_for_environment(
    pdf_bytes: Vec<u8>,
    source_path: &str,
    pages: Option<PdfPageRange>,
    turn_environment: &TurnEnvironment,
    turn_config: &Config,
    cancellation_token: CancellationToken,
) -> Result<PdfReadOutput, FunctionCallError> {
    if turn_environment.environment().is_remote() {
        return Err(FunctionCallError::RespondToModel(
            "Read cannot render PDF pages from a remote environment on the host; inspect the PDF inside the remote environment using a shell command instead."
                .to_string(),
        ));
    }
    validate_pdf_bytes(&pdf_bytes, source_path)?;

    let temp = tempfile::tempdir().map_err(|error| {
        FunctionCallError::RespondToModel(format!(
            "Failed to prepare temporary PDF workspace: {error}"
        ))
    })?;
    let canonical_temp =
        std::fs::canonicalize(temp.path()).unwrap_or_else(|_| temp.path().to_path_buf());
    let temp_dir_abs = AbsolutePathBuf::from_absolute_path(&canonical_temp).map_err(|error| {
        FunctionCallError::RespondToModel(format!(
            "Failed to resolve temporary PDF workspace: {error}"
        ))
    })?;

    let manager = SandboxManager::new();
    #[cfg(target_os = "macos")]
    let manager = manager.with_allowed_symlinked_codex_home(
        turn_environment
            .environment()
            .local_runtime_paths()
            .and_then(|paths| paths.allowed_symlinked_codex_home.clone()),
    );

    let ambient_permissions = turn_environment.permission_profile_with_workspace_roots();
    let should_sandbox = manager.should_sandbox(
        &ambient_permissions,
        SandboxablePreference::Auto,
        /*enforce_managed_network*/ false,
    );

    let runner = if should_sandbox {
        let temp_dir_uri = PathUri::from_abs_path(&temp_dir_abs);
        let mut entries = vec![
            FileSystemSandboxEntry::new(
                FileSystemPath::Special {
                    value: FileSystemSpecialPath::Root,
                },
                FileSystemAccessMode::Read,
            ),
            FileSystemSandboxEntry::new(temp_dir_uri.clone().into(), FileSystemAccessMode::Write),
        ];
        for entry in ambient_permissions.file_system_sandbox_policy().entries {
            if entry.access == FileSystemAccessMode::Deny {
                entries.push(entry);
            }
        }
        let pdf_permissions = PermissionProfile::from_runtime_permissions(
            &FileSystemSandboxPolicy::restricted(entries),
            NetworkSandboxPolicy::Restricted,
        );
        let sandbox_config = turn_environment.config();
        let windows_sandbox_type = effective_windows_sandbox_type(
            sandbox_config.windows_sandbox_type,
            sandbox_config.windows_sandbox_level,
        );
        let selected = manager.select_initial(
            &pdf_permissions,
            SandboxablePreference::Require,
            windows_sandbox_type,
            /*enforce_managed_network*/ false,
        );
        if selected == SandboxType::None {
            return Err(FunctionCallError::RespondToModel(
                "Read cannot render PDF pages because no OS sandbox is available to isolate poppler tools."
                    .to_string(),
            ));
        }
        let sandbox_exe = if cfg!(windows) {
            turn_config.codex_self_exe.as_ref()
        } else {
            turn_config.codex_linux_sandbox_exe.as_ref()
        };
        PdfCommandRunner::Sandboxed {
            manager,
            selection: SandboxSelection::Platform {
                preference: SandboxablePreference::Require,
                windows_sandbox: windows_sandbox_type,
            },
            permissions: pdf_permissions,
            temp_dir_uri,
            temp_dir_abs,
            sandbox_exe,
            use_legacy_landlock: sandbox_config.use_legacy_landlock,
            windows_sandbox_level: sandbox_config.windows_sandbox_level,
            cancellation_token,
        }
    } else {
        PdfCommandRunner::Unsandboxed { cancellation_token }
    };

    render_pdf_pages_with_runner(
        pdf_bytes,
        source_path,
        pages,
        &runner,
        Some((temp, canonical_temp)),
    )
    .await
}

fn validate_pdf_bytes(pdf_bytes: &[u8], source_path: &str) -> Result<(), FunctionCallError> {
    if pdf_bytes.is_empty() {
        return Err(FunctionCallError::RespondToModel(format!(
            "PDF file is empty: {source_path}"
        )));
    }
    if pdf_bytes.len() > PDF_MAX_EXTRACT_SIZE as usize {
        return Err(FunctionCallError::RespondToModel(format!(
            "PDF file exceeds maximum allowed size for page extraction ({PDF_MAX_EXTRACT_SIZE} bytes)."
        )));
    }
    if !pdf_bytes.starts_with(b"%PDF-") {
        return Err(FunctionCallError::RespondToModel(format!(
            "File is not a valid PDF (missing %PDF- header): {source_path}"
        )));
    }
    Ok(())
}

async fn render_pdf_pages_with_runner(
    pdf_bytes: Vec<u8>,
    source_path: &str,
    pages: Option<PdfPageRange>,
    runner: &PdfCommandRunner<'_>,
    existing_temp: Option<(tempfile::TempDir, PathBuf)>,
) -> Result<PdfReadOutput, FunctionCallError> {
    validate_pdf_bytes(&pdf_bytes, source_path)?;

    let (temp, work_dir) = match existing_temp {
        Some(pair) => pair,
        None => {
            let temp = tempfile::tempdir().map_err(|error| {
                FunctionCallError::RespondToModel(format!(
                    "Failed to prepare temporary PDF workspace: {error}"
                ))
            })?;
            let work_dir =
                std::fs::canonicalize(temp.path()).unwrap_or_else(|_| temp.path().to_path_buf());
            (temp, work_dir)
        }
    };
    let _temp_guard = temp;
    let pdf_path = work_dir.join("input.pdf");
    let output_prefix = work_dir.join("page");
    let write_path = pdf_path.clone();
    tokio::task::spawn_blocking(move || std::fs::write(write_path, pdf_bytes))
        .await
        .map_err(|error| {
            FunctionCallError::RespondToModel(format!(
                "Failed to prepare PDF for rendering: {error}"
            ))
        })?
        .map_err(|error| {
            FunctionCallError::RespondToModel(format!(
                "Failed to prepare PDF for rendering: {error}"
            ))
        })?;

    if pages.is_none()
        && pdf_page_count(runner, &pdf_path)
            .await
            .is_some_and(|page_count| page_count > PDF_INLINE_PAGE_LIMIT)
    {
        return Err(pdf_inline_page_limit_error());
    }

    let (first, last) = pages.map_or((1, PDF_INLINE_PAGE_LIMIT + 1), |range| {
        (range.first, range.last)
    });
    let args = vec![
        "-jpeg".to_string(),
        "-r".to_string(),
        "100".to_string(),
        "-f".to_string(),
        first.to_string(),
        "-l".to_string(),
        last.to_string(),
        pdf_path.to_string_lossy().into_owned(),
        output_prefix.to_string_lossy().into_owned(),
    ];
    let output = run_pdf_command(runner, "pdftoppm", args, PDF_RENDER_TIMEOUT)
        .await
        .map_err(|error| match error {
            PdfCommandError::NotFound => FunctionCallError::RespondToModel(
                "pdftoppm is not installed. Install poppler-utils (`brew install poppler` on macOS or `apt-get install poppler-utils` on Debian/Ubuntu) to read PDF files."
                    .to_string(),
            ),
            PdfCommandError::TimedOut => FunctionCallError::RespondToModel(
                "PDF page rendering timed out after 120 seconds".to_string(),
            ),
            PdfCommandError::Cancelled => {
                FunctionCallError::Blocked("tool call cancelled".to_string())
            }
            PdfCommandError::Other(message) => FunctionCallError::RespondToModel(format!(
                "Failed to start PDF page renderer: {message}"
            )),
        })?;
    if output.exit_code != 0 {
        if output.exit_code == 127
            || output.stderr.contains("command not found")
            || (output.stderr.contains("No such file or directory")
                && output.stderr.contains("pdftoppm"))
        {
            return Err(FunctionCallError::RespondToModel(
                "pdftoppm is not installed. Install poppler-utils (`brew install poppler` on macOS or `apt-get install poppler-utils` on Debian/Ubuntu) to read PDF files."
                    .to_string(),
            ));
        }
        let stderr = crate::tools::handlers::file_path::summarize_tool_argument(&output.stderr);
        return Err(FunctionCallError::RespondToModel(format!(
            "pdftoppm failed to render the PDF: {stderr}"
        )));
    }

    let mut page_paths = std::fs::read_dir(&work_dir)
        .map_err(|error| {
            FunctionCallError::RespondToModel(format!(
                "Failed to inspect rendered PDF pages: {error}"
            ))
        })?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|extension| extension == "jpg"))
        .collect::<Vec<_>>();
    page_paths.sort_by_key(|path| pdf_page_number(path).unwrap_or(usize::MAX));
    if page_paths.is_empty() {
        return Err(FunctionCallError::RespondToModel(
            "pdftoppm produced no output pages. The PDF may be invalid or the requested range may be outside the document."
                .to_string(),
        ));
    }
    if pages.is_none() && page_paths.len() > PDF_INLINE_PAGE_LIMIT {
        return Err(pdf_inline_page_limit_error());
    }

    let mut total_image_bytes = 0usize;
    let mut content = vec![FunctionCallOutputContentItem::InputText {
        text: format!(
            "PDF pages extracted: {} page(s) from {source_path}",
            page_paths.len()
        ),
    }];
    for page_path in page_paths {
        let bytes = std::fs::read(&page_path).map_err(|error| {
            FunctionCallError::RespondToModel(format!("Failed to read rendered PDF page: {error}"))
        })?;
        let image = load_for_prompt_bytes(
            &page_path,
            bytes,
            PromptImageMode::ResizeWithLimits(FILE_READ_IMAGE_RESIZE_LIMITS),
        )
        .map_err(|error| {
            FunctionCallError::RespondToModel(format!(
                "Failed to process rendered PDF page: {error}"
            ))
        })?;
        if image.bytes.len() > MAX_PDF_PAGE_IMAGE_BYTES {
            return Err(FunctionCallError::RespondToModel(format!(
                "Rendered PDF page is too large for the model ({} bytes).",
                image.bytes.len()
            )));
        }
        total_image_bytes = total_image_bytes.saturating_add(image.bytes.len());
        if total_image_bytes > MAX_PDF_IMAGES_TOTAL_BYTES {
            return Err(FunctionCallError::RespondToModel(format!(
                "Rendered PDF pages exceed the combined image limit of {MAX_PDF_IMAGES_TOTAL_BYTES} bytes. Read a smaller page range."
            )));
        }
        content.push(FunctionCallOutputContentItem::InputImage {
            image: ImageReference::Inline {
                image_url: image.into_data_url().into(),
            },
            detail: Some(DEFAULT_IMAGE_DETAIL),
        });
    }
    let event_summary = format!(
        "Read {} PDF page(s) from `{source_path}`",
        content.len().saturating_sub(1)
    );
    Ok(PdfReadOutput {
        content,
        event_summary,
    })
}

enum PdfCommandError {
    NotFound,
    TimedOut,
    Cancelled,
    Other(String),
}

async fn run_pdf_command(
    runner: &PdfCommandRunner<'_>,
    program: &str,
    args: Vec<String>,
    command_timeout: Duration,
) -> Result<PdfCommandResult, PdfCommandError> {
    match runner {
        PdfCommandRunner::Unsandboxed { cancellation_token } => {
            let mut command = Command::new(program);
            command
                .args(&args)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true);
            let output = timeout(command_timeout, command.output())
                .or_cancel(cancellation_token)
                .await
                .map_err(|_| PdfCommandError::Cancelled)?
                .map_err(|_| PdfCommandError::TimedOut)?
                .map_err(|error| {
                    if error.kind() == std::io::ErrorKind::NotFound {
                        PdfCommandError::NotFound
                    } else {
                        PdfCommandError::Other(error.to_string())
                    }
                })?;
            Ok(PdfCommandResult {
                exit_code: output.status.code().unwrap_or(1),
                stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
                stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            })
        }
        PdfCommandRunner::Sandboxed {
            manager,
            selection,
            permissions,
            temp_dir_uri,
            temp_dir_abs,
            sandbox_exe,
            use_legacy_landlock,
            windows_sandbox_level,
            cancellation_token,
        } => {
            let mut env = HashMap::new();
            if let Ok(path) = std::env::var("PATH") {
                env.insert("PATH".to_string(), path);
            }
            let temp_str = temp_dir_abs.as_path().to_string_lossy().into_owned();
            env.insert("HOME".to_string(), temp_str.clone());
            env.insert("TMPDIR".to_string(), temp_str.clone());
            env.insert("TEMP".to_string(), temp_str.clone());
            env.insert("TMP".to_string(), temp_str);
            let workspace_roots = [temp_dir_uri.clone()];
            let request = ExecRequest::prepare_local_sandbox(
                manager,
                SandboxTransformRequest {
                    command: SandboxCommand {
                        program: program.into(),
                        args,
                        cwd: temp_dir_uri.clone(),
                        env,
                        managed_network: None,
                        additional_permissions: None,
                    },
                    permissions,
                    workspace_roots: Some(&workspace_roots),
                    selection: *selection,
                    network: SandboxNetwork::new(
                        /*enforce_managed_network*/ false, /*network*/ None,
                        /*environment_id*/ None,
                    ),
                    sandbox_policy_cwd: temp_dir_uri,
                    executables: SandboxExecutables::Launcher(sandbox_exe.map(PathBuf::as_path)),
                    use_legacy_landlock: *use_legacy_landlock,
                    windows_sandbox_level: *windows_sandbox_level,
                },
                ExecOptions {
                    expiration: ExecExpiration::TimeoutOrCancellation {
                        timeout: command_timeout,
                        cancellation: cancellation_token.child_token(),
                    },
                    capture_policy: ExecCapturePolicy::FullBufferWithExpiration,
                },
                SandboxOverride::NoOverride,
            )
            .await
            .map_err(|error| PdfCommandError::Other(error.to_string()))?;

            let output = execute_env(request, /*stdout_stream*/ None)
                .await
                .map_err(|error| match error.details() {
                    CodexErrorDetails::Io(io_err)
                        if io_err.kind() == std::io::ErrorKind::NotFound =>
                    {
                        PdfCommandError::NotFound
                    }
                    CodexErrorDetails::Sandbox(SandboxErr::Timeout { .. }) => {
                        PdfCommandError::TimedOut
                    }
                    CodexErrorDetails::TurnAborted => PdfCommandError::Cancelled,
                    CodexErrorDetails::Sandbox(SandboxErr::Denied { output, .. }) => {
                        PdfCommandError::Other(format!(
                            "sandbox denied execution (exit {}): {}",
                            output.exit_code, output.stderr.text
                        ))
                    }
                    _ => PdfCommandError::Other(error.to_string()),
                })?;
            Ok(PdfCommandResult {
                exit_code: output.exit_code,
                stdout: output.stdout.text,
                stderr: output.stderr.text,
            })
        }
    }
}

async fn pdf_page_count(runner: &PdfCommandRunner<'_>, path: &Path) -> Option<usize> {
    let output = run_pdf_command(
        runner,
        "pdfinfo",
        vec![path.to_string_lossy().into_owned()],
        PDF_INFO_TIMEOUT,
    )
    .await
    .ok()?;
    if output.exit_code != 0 {
        return None;
    }
    parse_pdf_page_count(&output.stdout)
}

fn parse_pdf_page_count(output: &str) -> Option<usize> {
    output.lines().find_map(|line| {
        let value = line.strip_prefix("Pages:")?.trim();
        value.parse().ok()
    })
}

fn pdf_inline_page_limit_error() -> FunctionCallError {
    FunctionCallError::RespondToModel(format!(
        "This PDF has more than {PDF_INLINE_PAGE_LIMIT} pages, which is too many to read at once. Use the pages parameter to read a specific range such as `1-4`. Maximum {PDF_MAX_PAGES_PER_READ} pages per request."
    ))
}

fn pdf_page_number(path: &Path) -> Option<usize> {
    let stem = path.file_stem()?.to_str()?;
    stem.rsplit_once('-')?.1.parse().ok()
}

#[cfg(test)]
#[path = "file_read_pdf_tests.rs"]
mod tests;
