/// Centralized MCP error codes.
///
/// Each error has a unique VMP code for log correlation. The message text is
/// meant to be actionable for an LLM — it explains what went wrong and how to
/// recover.
///
/// # Codes
///
/// | Code  | RPC code | Meaning                                  |
/// |-------|----------|------------------------------------------|
/// | VMP-101 | -32603 | Kubernetes API error (cluster unreachable, permission denied, etc.) |
/// | VMP-102 | -32603 | Diagnostic API unavailable or item disabled |
/// | VMP-103 | -32603 | Diagnostic API denied the MCP identity   |
/// | VMP-201 | -32602 | Invalid or missing parameter             |
/// | VMP-202 | -32602 | Resource not found                       |
/// | VMP-204 | -32602 | Instance not found (delete)              |
/// | VMP-205 | -32602 | Namespace missing required label         |
/// | VMP-301 | -32003 | Insufficient permissions                 |

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct McpError {
    pub code: &'static str,
    pub rpc_code: i32,
}

impl McpError {
    pub const FORBIDDEN: Self = Self {
        code: "VMP-301",
        rpc_code: -32003,
    };
    pub const INSTANCE_NOT_FOUND: Self = Self {
        code: "VMP-204",
        rpc_code: -32602,
    };
    pub const INVALID_PARAM: Self = Self {
        code: "VMP-201",
        rpc_code: -32602,
    };
    pub const K8S_ERROR: Self = Self {
        code: "VMP-101",
        rpc_code: -32603,
    };
    pub const MISSING_LABEL: Self = Self {
        code: "VMP-205",
        rpc_code: -32602,
    };
    pub const NOT_FOUND: Self = Self {
        code: "VMP-202",
        rpc_code: -32602,
    };
}
