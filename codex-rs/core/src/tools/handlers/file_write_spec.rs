use codex_tools::JsonSchema;
use codex_tools::ResponsesApiTool;
use codex_tools::ToolSpec;
use std::collections::BTreeMap;

pub(crate) const FILE_WRITE_TOOL_NAME: &str = "Write";

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct FileWriteToolOptions {
    pub include_environment_id: bool,
}

pub(crate) fn create_file_write_tool(options: FileWriteToolOptions) -> ToolSpec {
    let mut properties = BTreeMap::from([
        (
            "file_path".to_string(),
            JsonSchema::string(Some("The absolute path to the file to create".to_string())),
        ),
        (
            "content".to_string(),
            JsonSchema::string(Some("The content to write to the file".to_string())),
        ),
    ]);
    if options.include_environment_id {
        properties.insert(
            "environment_id".to_string(),
            JsonSchema::string(Some(
                "The ID of the environment whose filesystem should be modified".to_string(),
            )),
        );
    }

    ToolSpec::Function(ResponsesApiTool {
        name: FILE_WRITE_TOOL_NAME.to_string(),
        description: "Writes content to a new file. Parent directories are created when needed. This tool fails when the target is an existing non-empty file; use Read and Edit to modify existing files. The file_path must be absolute.".to_string(),
        strict: false,
        defer_loading: None,
        parameters: JsonSchema::object(
            properties,
            Some(vec!["file_path".to_string(), "content".to_string()]),
            Some(false.into()),
        ),
        output_schema: None,
    })
}

#[cfg(test)]
#[path = "file_write_spec_tests.rs"]
mod tests;
