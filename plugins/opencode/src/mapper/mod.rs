mod events;
mod options;
mod prompt;

pub use events::{
    OUTPUT_LIMIT, cap_output, extract_terminal_output_delta, map_session_update, map_stop_reason,
    map_turn_usage,
};
pub use options::{
    AcpCapabilities, AcpConfigOption, AcpPromptCapabilities, AcpSessionCapabilities,
    OptionDispatchKind, build_initialize_params, deduplicate_wire_options, find_acp_option,
    is_semantic_category, merge_wire_options, parse_acp_options, parse_initialize_capabilities,
};
pub use prompt::{
    ParsedPermissionRequest, build_permission_outcome, build_prompt_params, is_read_only_tool_kind,
    parse_permission_request, pick_permission_option,
};

pub(crate) fn str_at<'a>(value: &'a serde_json::Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(serde_json::Value::as_str)
}
