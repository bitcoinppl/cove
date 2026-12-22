//! Wallet arithmetic, backup framing and write policy shared by Cove and its proofs
#![no_std]
#![deny(missing_docs)]

pub mod backup;
pub mod backup_policy;
pub mod balance;
pub mod fee_bump;
pub mod max;
pub mod output;
