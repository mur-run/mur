//! Which render engine deep research uses, and what setup installs for it.

use std::path::Path;

use mur_common::deps::registry::CuratedRecipe;

use crate::cmd::deep_research::provision::{
    LIGHTPANDA_RELATIVE, OBSCURA_RELATIVE, OBSCURA_WORKER_RELATIVE,
};

/// The engine the gateway will pick when no `render_engine` is configured.
/// mur-core does not depend on `mur-research-gateway`, so this mirrors its
/// `auto_detect_render_engine` (`mur-research-gateway/src/config.rs:373`);
/// keep the two in the same order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RenderEngine {
    Lightpanda,
    Obscura,
    AgentBrowser,
}

impl RenderEngine {
    pub(super) fn name(self) -> &'static str {
        match self {
            RenderEngine::Lightpanda => "lightpanda",
            RenderEngine::Obscura => "obscura",
            RenderEngine::AgentBrowser => "agent-browser",
        }
    }
}

/// Same order as the gateway: native lightpanda → obscura (both binaries) →
/// agent-browser. Existence only, like the gateway — a broken lightpanda is
/// still the one that gets picked.
pub fn auto_detect_engine(mur_home: &Path) -> RenderEngine {
    if mur_home.join(LIGHTPANDA_RELATIVE).exists() {
        return RenderEngine::Lightpanda;
    }
    if mur_home.join(OBSCURA_RELATIVE).exists() && mur_home.join(OBSCURA_WORKER_RELATIVE).exists() {
        return RenderEngine::Obscura;
    }
    RenderEngine::AgentBrowser
}

/// The npm fallback (spec D2b), in order — used only on a platform with no
/// curated Lightpanda recipe. `agent-browser install` pulls the
/// Chrome-for-Testing build the chrome engine falls back to; without it the
/// npm package alone cannot render.
pub const INSTALL_STEPS: &[&[&str]] = &[
    &["npm", "i", "-g", "agent-browser@latest"],
    &["agent-browser", "install"],
];

/// What setup offers to install when no render browser is present.
///
/// Native Lightpanda first (spec D2), from the same curated, sha256-pinned
/// recipe `mur fleet install-deps` uses — it is what the gateway auto-detects
/// first, and the one that actually rendered under the sandbox. npm
/// agent-browser only where no Lightpanda build exists for the platform.
#[derive(Debug, Clone, PartialEq)]
pub enum InstallPlan {
    Lightpanda(CuratedRecipe),
    AgentBrowser,
}

/// Pick the plan for `platform` (`mur_common::deps::current_platform()`).
pub fn install_plan(platform: &str) -> InstallPlan {
    match mur_common::deps::registry::recipe("lightpanda", platform) {
        Some(r) => InstallPlan::Lightpanda(r),
        None => InstallPlan::AgentBrowser,
    }
}

/// The browser setup's consent prompt names: the one `install_plan` would put
/// in place for `platform`, which is also the one the gateway then
/// auto-detects first. Lightpanda where a curated recipe exists, agent-browser
/// (the npm fallback) elsewhere.
pub fn render_browser_name(platform: &str) -> &'static str {
    match install_plan(platform) {
        InstallPlan::Lightpanda(_) => "lightpanda",
        InstallPlan::AgentBrowser => "agent-browser",
    }
}

/// Declare native Lightpanda in the fleet's `requires_programs`, so
/// `mur fleet doctor/install-deps deep-research` see it and can install it
/// from the curated recipe. Only on platforms that have a recipe — elsewhere
/// the declaration would be an uninstallable, permanently "missing" dep.
/// Idempotent: returns false when nothing was added.
pub fn declare_lightpanda(fleet: &mut mur_common::fleet::Fleet, platform: &str) -> bool {
    if mur_common::deps::registry::recipe("lightpanda", platform).is_none()
        || fleet
            .requires_programs
            .iter()
            .any(|d| d.name == "lightpanda")
    {
        return false;
    }
    fleet.requires_programs.push(mur_common::deps::ProgramDep {
        name: "lightpanda".into(),
        detect: mur_common::deps::DetectMethod::File {
            file: "aura/lightpanda".into(),
        },
        reason: "render browser for JS-only pages (deep-research gateway)".into(),
        hint: Some("mur deep-research setup".into()),
        registry: Some("lightpanda".into()),
        recipe: None,
    });
    true
}
