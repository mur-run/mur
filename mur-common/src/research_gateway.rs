//! Wire constants shared by `mur-research-gateway` and the deep-research setup
//! in `mur-core`. They live here because `mur-core` does not depend on the
//! gateway crate; both depend on `mur-common`.

/// Wire name of the gateway's read-only page tool. Deep-research provisioning
/// exempts this tool from result compression, so both sides must agree exactly.
pub const RESEARCH_GATEWAY_FETCH_TOOL: &str = "fetch";

/// Wire name of the gateway's search tool.
pub const RESEARCH_GATEWAY_SEARCH_TOOL: &str = "search";
