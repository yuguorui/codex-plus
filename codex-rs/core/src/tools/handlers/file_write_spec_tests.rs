use super::*;
use pretty_assertions::assert_eq;
use serde_json::json;

#[test]
fn file_write_spec_matches_new_file_shape() {
    assert_eq!(
        serde_json::to_value(create_file_write_tool(FileWriteToolOptions::default()))
            .expect("serialize Write spec"),
        json!({
            "type": "function",
            "name": "Write",
            "description": "Writes content to a new file. Parent directories are created when needed. This tool fails when the target is an existing non-empty file; use Read and Edit to modify existing files. The file_path must be absolute.",
            "strict": false,
            "parameters": {
                "type": "object",
                "properties": {
                    "file_path": {
                        "type": "string",
                        "description": "The absolute path to the file to create"
                    },
                    "content": {
                        "type": "string",
                        "description": "The content to write to the file"
                    }
                },
                "required": ["file_path", "content"],
                "additionalProperties": false
            }
        })
    );
}

#[test]
fn file_write_spec_can_select_an_environment() {
    let tool = serde_json::to_value(create_file_write_tool(FileWriteToolOptions {
        include_environment_id: true,
    }))
    .expect("serialize Write spec");

    assert_eq!(
        tool["parameters"]["properties"]["environment_id"],
        json!({
            "type": "string",
            "description": "The ID of the environment whose filesystem should be modified"
        })
    );
}
