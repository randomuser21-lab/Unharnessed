//! The `ipython` tool: persistent Python REPL execution through a kernel.
//!
//! The model-facing definition, result text composition, and the rlm bootstrap
//! code. Kernel process management itself lives behind the
//! [`IpythonKernelProvisioner`] trait, owned by the kernel manager module.
//!
//! Layout: [`types`] (kernel-facing types and the provisioner seam), [`schema`]
//! (model-facing schema and argument normalization), [`run`] (single-cell
//! execution), [`output`] (background-output files), [`batch`] (detached
//! single-cell background execution), and [`definition`] (the tool definition
//! itself).

pub(crate) mod batch;
pub(crate) mod definition;
pub(crate) mod output;
pub(crate) mod run;
pub(crate) mod schema;
pub(crate) mod types;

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

    /// The array form is gone: normalization only unwraps a single-element
    /// array (a string, or the `{"code": "..."}` object some models emit).
    /// Everything else is left for the executor to reject with a clear error.
    #[test]
    fn normalize_unwraps_one_element_arrays_only() {
        // A bare string is already the canonical form.
        assert_eq!(
            normalize_ipython_arguments(json!({ "code": "print(1)" }))["code"],
            json!("print(1)")
        );

        // A one-element string array unwraps to its string.
        assert_eq!(
            normalize_ipython_arguments(json!({ "code": ["print(1)"] }))["code"],
            json!("print(1)")
        );

        // A one-element `[{"code": "..."}]` array unwraps to its string.
        assert_eq!(
            normalize_ipython_arguments(json!({ "code": [{"code": "print(1)"}] }))["code"],
            json!("print(1)")
        );

        // Two or more cells stay an array: the executor rejects them.
        assert_eq!(
            normalize_ipython_arguments(json!({ "code": ["a", "b"] }))["code"],
            json!(["a", "b"])
        );

        // An empty array stays an array (rejected downstream).
        assert_eq!(
            normalize_ipython_arguments(json!({ "code": [] }))["code"],
            json!([])
        );

        // A one-element array of a non-string stays an array (rejected).
        assert_eq!(
            normalize_ipython_arguments(json!({ "code": [1] }))["code"],
            json!([1])
        );
    }
}
