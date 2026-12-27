use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::v1::schema::Implementation;

pub const UPSTREAM_TARGET: &str = "acp-agent";
pub const UPSTREAM_PROTOCOL: &str = "acp-v1";
pub const VERIFIED_ACP_PROTOCOL_VERSION: u16 = 1;
pub const UPSTREAM_VERIFIED_VERSION: &str = "1";
pub const UPSTREAM_TESTED_RANGE: &str = "1";
pub const UPSTREAM_COMPAT_POLICY: &str = "warn-on-untested";

/// Evaluates an ACP agent's negotiated `protocolVersion` against the verified v1 target.
///
/// Never blocks execution: returns `None` when the agent negotiated v1, or a human-readable
/// soft warning message when running in best-effort mode against an untested protocol version.
pub fn evaluate_protocol_compatibility(
    protocol_version: ProtocolVersion,
    agent_info: Option<&Implementation>,
) -> Option<String> {
    let actual = protocol_version.as_u16();
    if actual == VERIFIED_ACP_PROTOCOL_VERSION {
        return None;
    }

    let agent_detail = match agent_info {
        Some(info) if !info.name.trim().is_empty() && !info.version.trim().is_empty() => {
            format!(" (agent '{}' version '{}')", info.name, info.version)
        }
        Some(info) if !info.name.trim().is_empty() => format!(" (agent '{}')", info.name),
        Some(info) if !info.version.trim().is_empty() => {
            format!(" (agent version '{}')", info.version)
        }
        _ => String::new(),
    };

    Some(format!(
        "ACP agent negotiated protocolVersion {actual}{agent_detail}, whereas this plugin was verified against ACP protocol v{VERIFIED_ACP_PROTOCOL_VERSION}; continuing in best-effort mode."
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verified_protocol_v1_is_silent() {
        let info = Implementation::new("mock-acp-agent", "0.1.0");
        assert_eq!(
            evaluate_protocol_compatibility(ProtocolVersion::V1, Some(&info)),
            None
        );
        assert_eq!(
            evaluate_protocol_compatibility(ProtocolVersion::V1, None),
            None
        );
    }

    #[test]
    fn newer_or_different_protocol_version_returns_best_effort_warning() {
        let info = Implementation::new("future-acp-agent", "2.4.0");
        let warning = evaluate_protocol_compatibility(ProtocolVersion::from(2u16), Some(&info))
            .expect("protocol v2 must emit soft warning");
        assert!(warning.contains("protocolVersion 2"), "got: {warning}");
        assert!(warning.contains("future-acp-agent"), "got: {warning}");
        assert!(warning.contains("2.4.0"), "got: {warning}");
        assert!(warning.contains("v1"), "got: {warning}");
        assert!(warning.contains("best-effort"), "got: {warning}");

        let minimal = evaluate_protocol_compatibility(ProtocolVersion::from(2u16), None)
            .expect("protocol v2 without agentInfo must still emit warning");
        assert!(minimal.contains("protocolVersion 2"), "got: {minimal}");
        assert!(minimal.contains("best-effort"), "got: {minimal}");
    }
}
