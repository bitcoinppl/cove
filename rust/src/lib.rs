#![deny(
    clippy::fn_params_excessive_bools,
    clippy::match_same_arms,
    clippy::option_option,
    clippy::struct_excessive_bools
)]
// Allow lints that are problematic due to uniffi requirements or too invasive
#![allow(clippy::cast_precision_loss)]
#![allow(clippy::cast_sign_loss)]
#![allow(clippy::cast_possible_wrap)]
#![allow(clippy::cast_lossless)]
#![allow(clippy::needless_pass_by_ref_mut)]
#![allow(clippy::items_after_statements)]
#![allow(clippy::doc_markdown)]
#![allow(clippy::significant_drop_in_scrutinee)]
#![allow(clippy::struct_field_names)]
#![allow(clippy::too_many_lines)]
#![allow(clippy::missing_fields_in_debug)]
#![allow(clippy::inline_always)]
#![allow(clippy::trivially_copy_pass_by_ref)]
#![allow(clippy::wildcard_imports)]
#![allow(clippy::implicit_clone)]
#![allow(clippy::unchecked_time_subtraction)]
#![allow(clippy::default_trait_access)]
#![allow(clippy::assigning_clones)]
#![allow(clippy::manual_let_else)]
#![allow(clippy::match_wildcard_for_single_variants)]
#![allow(clippy::map_unwrap_or)]
#![allow(clippy::or_fun_call)]
#![allow(clippy::needless_collect)]
// tests own their runtimes (`#[tokio::test]` builds one) and spawn on them; the lib build without
// `cfg(test)` still lints every production path
#![cfg_attr(test, allow(clippy::disallowed_methods, reason = "tests run on their own runtimes"))]

mod database;

#[cfg(test)]
mod test_support;

#[cfg(test)]
mod hardware_signing_tests;

mod address_ownership;
mod app;
mod bootstrap;
mod router;

mod auth;
mod autocomplete;
mod backup;
mod bdk_store;
mod build;
mod converter;
mod custom_block_explorer;
mod diagnostics;
mod discovery_scanner;
mod feature_flags;
mod fee_client;
mod fiat;
mod file_handler;
mod hardware_export;
mod historical_price_service;
mod key_teleport;
mod keys;
mod label_manager;
mod loading_popup;
mod manager;
mod mnemonic;
mod multi_format;
mod node;
mod node_connect;
mod node_discovery;
mod pending_wallet;
mod push_tx;
mod qr_scanner;
mod receive_address_watcher;
mod reporting;
mod retry;
mod seed_qr;
mod send_flow;
mod signed_import;
mod tap_card;
mod tor;
mod transaction;
mod transaction_watcher;
mod transfer_destination;
mod transfer_labels;
mod ur;
mod wallet;
mod wallet_identity;
mod wallet_lifecycle;
mod wallet_secret;
mod word_validator;
mod word_verify_state_machine;
mod xpub;

::cove_tap_card::uniffi_reexport_scaffolding!();
::cove_util::uniffi_reexport_scaffolding!();
::cove_nfc::uniffi_reexport_scaffolding!();
::cove_types::uniffi_reexport_scaffolding!();
::cove_device::uniffi_reexport_scaffolding!();

uniffi::setup_scaffolding!();

// re-export types from crates that are are used
use cove_common::logging;
use cove_device::device;
use cove_device::keychain;
use cove_types::color;
use cove_types::color_scheme;
use cove_types::network;
use cove_types::psbt;

use std::path::PathBuf;

#[derive(Debug, Clone, uniffi::Error, thiserror::Error)]
#[uniffi(flat_error)]
pub enum InitError {
    #[error("Failed to set root data directory: {0}")]
    RootDataDirAlreadySet(String),
}

/// set root data directory before any database access
/// required for Android to specify app-specific storage path
#[uniffi::export]
fn set_root_data_dir(path: String) -> Result<(), InitError> {
    cove_common::consts::set_root_data_dir(PathBuf::from(path))
        .map_err(InitError::RootDataDirAlreadySet)
}
