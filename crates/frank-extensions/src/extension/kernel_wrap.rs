//! An eval kernel's launch: the sandbox wrap a lane's kernels run under (`KernelWrap`), the
//! interpreter or runtime a kernel's command names (`kernel_command`), and the kernels that start
//! on their first `eval` call (`lazy_kernels`).

use super::*;
use super::plan::{find_on_path, runtime_found};

/// The sandbox a lane's eval kernels run under, see [`KernelWrap`].
#[derive(Debug, Clone)]
pub struct KernelWrap {
    /// The program and its leading arguments that wrap a kernel's own command, the program first.
    pub prefix: Vec<String>,
    /// The variables the wrapped kernel runs with.
    pub env: BTreeMap<String, String>,
}

/// Why a kernel's command is not available. `NotInstalled` is a runtime that is not on this machine:
/// the kernel stays listed and its first cell says so. `Broken` is a configured interpreter or runtime
/// path that does not exist, which warns at start.
#[derive(Debug)]
pub(super) enum KernelGap {
    NotInstalled(String),
    Broken(String),
}

impl KernelGap {
    pub(super) fn into_message(self) -> String {
        match self {
            Self::NotInstalled(message) | Self::Broken(message) => message,
        }
    }
}

/// The bundled kernels settings enable and the grants reach, which the first `eval` call for a
/// language starts. A grant that also reaches a kernel's own tools starts that kernel eagerly in
/// `StartedPieces::start`, so its tools are in the list from turn one. A kernel whose configured
/// interpreter or JS runtime path is missing is dropped here with the warning an eager start gave;
/// one whose runtime is not installed stays listed, so the model's first cell gets the reason.
/// `open` and `process_free` both decide the list here.
pub(super) fn lazy_kernels(
    settings: &Settings,
    eval: &EvalSettings,
    grants: &[String],
    cwd: &Path,
    trusted: bool,
    warnings: &Warnings,
) -> Vec<Bundled> {
    let eval_granted = grants.iter().any(|grant| grant == frank_tool_api::names::EVAL.as_str());
    [(Bundled::PyEval, eval.python), (Bundled::JsEval, eval.js)]
        .into_iter()
        .filter(|(_, on)| *on)
        .map(|(piece, _)| piece)
        .filter(|piece| eval_granted && !own_tools_reached(*piece, settings, grants))
        .filter(|piece| match kernel_command(*piece, eval, cwd, trusted) {
            Ok(_) | Err(KernelGap::NotInstalled(_)) => true,
            Err(KernelGap::Broken(warning)) => {
                warn(
                    warnings,
                    format!("Extension {} failed: {warning}", piece.name()),
                );
                false
            }
        })
        .collect()
}

/// The Python interpreter: `eval.pythonInterpreter` when set, else the first existing virtualenv
/// or conda env, then the project venvs when the project is trusted, else the first `python` or
/// `python3` on PATH.
fn python_interpreter(setting: &str, cwd: &Path, trusted: bool) -> Option<PathBuf> {
    if !setting.is_empty() {
        let path = expand_tilde(setting).ok()?;
        return Some(if path.is_absolute() {
            path
        } else {
            cwd.join(path)
        });
    }
    let mut candidates = Vec::new();
    if let Some(venv) = std::env::var_os("VIRTUAL_ENV") {
        candidates.push(PathBuf::from(venv).join("bin").join("python"));
    }
    if let Some(conda) = std::env::var_os("CONDA_PREFIX") {
        candidates.push(PathBuf::from(conda).join("bin").join("python"));
    }
    if trusted {
        candidates.push(cwd.join(".venv").join("bin").join("python"));
        candidates.push(cwd.join("venv").join("bin").join("python"));
    }
    candidates
        .into_iter()
        .find(|path| path.is_file())
        .or_else(|| ["python", "python3"].into_iter().find_map(find_on_path))
}

/// The Python interpreter a Python kernel or a Python tool runs under, see [`kernel_command`].
pub fn python_command(eval: &EvalSettings, cwd: &Path, trusted: bool) -> Result<String, String> {
    kernel_command(Bundled::PyEval, eval, cwd, trusted).map_err(KernelGap::into_message)
}

/// The command a kernel's cells run, or why it cannot: the configured interpreter, then the venv and
/// PATH probes for Python; the configured runtime on PATH for JavaScript. Both the open-time
/// availability check and the first-call plan share it, so a kernel the model is offered is one that
/// can start.
pub(super) fn kernel_command(
    piece: Bundled,
    eval: &EvalSettings,
    cwd: &Path,
    trusted: bool,
) -> Result<String, KernelGap> {
    match piece {
        Bundled::PyEval => {
            let Some(path) = python_interpreter(&eval.python_interpreter, cwd, trusted) else {
                return Err(if eval.python_interpreter.is_empty() {
                    KernelGap::NotInstalled(
                        "Python cells are off: python3 is not installed (install it from python.org/downloads, or set eval.pythonInterpreter)"
                            .to_owned(),
                    )
                } else {
                    KernelGap::Broken("Python executable not found on PATH".to_owned())
                });
            };
            let command = path.to_string_lossy().into_owned();
            // A configured `eval.pythonInterpreter` is returned without an existence check, so a
            // path that is not there is dropped here, like a missing runtime is.
            if runtime_found(&command) {
                Ok(command)
            } else {
                Err(KernelGap::Broken(format!(
                    "Python interpreter {command} does not exist"
                )))
            }
        }
        Bundled::JsEval if runtime_found(&eval.js_runtime) => Ok(eval.js_runtime.clone()),
        Bundled::JsEval if Path::new(&eval.js_runtime).components().count() > 1 => Err(
            KernelGap::Broken(format!("JS runtime {} not found on PATH", eval.js_runtime)),
        ),
        Bundled::JsEval => Err(KernelGap::NotInstalled(format!(
            "JavaScript cells are off: {} is not installed (install it from bun.sh, or set eval.jsRuntime)",
            eval.js_runtime
        ))),
        _ => Err(KernelGap::Broken(format!(
            "Extension {} is not an eval kernel",
            piece.name()
        ))),
    }
}
