//! The `ipython` tool: persistent Python REPL execution through a kernel.
//!
//! Port of the tool side of `packages/coding-agent/src/core/tools/ipython.ts`:
//! the model-facing definition, result text composition, and the rlm bootstrap
//! code. Kernel process management itself lives behind the
//! [`IpythonKernelProvisioner`] trait (TS: `ReplKernelManager`), owned by the
//! kernel manager module.
//!
//! Layout: [`types`] (kernel-facing types and the provisioner seam), [`schema`]
//! (model-facing schema and argument normalization), [`run`] (single-cell
//! execution), [`output`] (background-output files), [`wait_for`] (the
//! `wait_for` barrier), [`batch`] (concurrent and isolated batches), and
//! [`definition`] (the tool definition itself).

pub(crate) mod batch;
pub(crate) mod definition;
pub(crate) mod output;
pub(crate) mod run;
pub(crate) mod schema;
pub(crate) mod text;
pub(crate) mod types;
pub(crate) mod wait_for;

pub use definition::create_ipython_tool_definition;
pub use output::purge_orphan_output_dirs;
pub use types::{
    BootstrapProgressHandler, ExecuteResult, ExecuteStatus, IpythonKernelProvisioner,
    IpythonToolOptions, KernelAttachment, KernelErrorInfo, KernelExecError, KernelExecuteOptions,
    KernelExecutor,
};

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::schema::normalize_ipython_arguments;

    #[test]
    fn normalize_accepts_legacy_string_and_object_items() {
        let legacy = normalize_ipython_arguments(json!({"code": "print(1)"}));
        assert_eq!(legacy["code"], json!(["print(1)"]));

        let objects = normalize_ipython_arguments(
            json!({"code": [{"code": "print(1)"}, {"code": "print(2)"}]}),
        );
        assert_eq!(objects["code"], json!(["print(1)", "print(2)"]));

        let plain = normalize_ipython_arguments(json!({"code": ["print(1)"]}));
        assert_eq!(plain["code"], json!(["print(1)"]));

        let invalid = normalize_ipython_arguments(json!({"code": [1]}));
        assert_eq!(invalid["code"], json!([1]));
    }
}
