pub const ROLE_CONFIG_META_PREFIX: &str = "role.config.";

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RoleConfigOverride {
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub instruction_append: Option<String>,
    #[serde(default)]
    pub allowed_builtin_tools: Option<Vec<String>>,
    #[serde(default)]
    pub allowed_external_mcp_servers: Option<Vec<String>>,
    #[serde(default)]
    pub max_external_tools: Option<usize>,
    #[serde(default)]
    pub max_external_schema_tokens: Option<usize>,
    /// Authorization class of a custom role (`custom_role_bases`); absent keeps the least-privilege default.
    #[serde(default)]
    pub base_role: Option<String>,
}
