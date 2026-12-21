//! Release switches shared by the Rust core and both mobile clients

/// Enable the unified dashboard, portfolio worker and disposable projections together
pub const UNIFIED_DASHBOARD_ENABLED: bool = false;

/// Whether the apps should show the dashboard and sidebar balances
#[uniffi::export]
pub fn unified_dashboard_enabled() -> bool {
    UNIFIED_DASHBOARD_ENABLED
}
