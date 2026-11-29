//! Jito MEV owed to a wallet's stake accounts (Kobe API) and whether each leaf was claimed.
//!
//! A claim creates a ClaimStatus account that lives until the tip distribution account
//! expires, so inside the claim window "ClaimStatus exists" means "paid".

use anyhow::{Context, Result};
use serde::Deserialize;
use solana_rpc_client::rpc_client::RpcClient;
use solana_sdk::pubkey::Pubkey;
use std::collections::BTreeSet;
use std::str::FromStr;

const KOBE: &str = "https://kobe.mainnet.jito.network/api/v1/staker_rewards";
/// Leaves under this are in the merkle tree but Jito's claim bot skips them.
pub const CLAIM_FLOOR: u64 = 5_000;

#[derive(Deserialize)]
struct KobePage {
    rewards: Vec<KobeLeaf>,
}

#[derive(Deserialize)]
struct KobeLeaf {
    claimant: String,
    epoch: u64,
    amount: u64,
    claim_status_account: String,
    priority_fee_amount: Option<u64>,
    priority_fee_claim_status_account: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Claimed,
    /// Tree for the previous epoch; Jito's bot is still working through it.
    Pending,
    BelowFloor,
    Unclaimed,
}

#[derive(Clone, Debug)]
pub struct Leaf {
    pub claimant: Pubkey,
    pub epoch: u64,
    pub amount: u64,
    pub claim_status: Pubkey,
    pub status: Status,
}

/// Leaves for every stake account whose stake authority is in `authorities`,
/// for tree epochs `[current - epochs, current - 1]`.
pub fn leaves(
    rpc: &RpcClient,
    authorities: &BTreeSet<Pubkey>,
    current: u64,
    epochs: u64,
) -> Result<Vec<Leaf>> {
    let http = reqwest::blocking::Client::builder()
        .user_agent(concat!("stake-harvest/", env!("CARGO_PKG_VERSION")))
        .timeout(std::time::Duration::from_secs(60))
        .build()?;
    let mut out = Vec::new();
    for authority in authorities {
        for epoch in current.saturating_sub(epochs)..current {
            let page: KobePage = http
                .get(KOBE)
                .query(&[
                    ("stake_authority", authority.to_string()),
                    ("epoch", epoch.to_string()),
                    ("limit", "10000".into()),
                ])
                .send()
                .and_then(|r| r.error_for_status())
                .and_then(|r| r.json())
                .with_context(|| format!("Kobe staker_rewards for epoch {epoch}"))?;
            for l in page.rewards {
                // Kobe answers per stake authority; it reports the epoch it was asked for.
                if l.epoch != epoch {
                    continue;
                }
                let claimant = Pubkey::from_str(&l.claimant)?;
                out.push(Leaf {
                    claimant,
                    epoch,
                    amount: l.amount,
                    claim_status: Pubkey::from_str(&l.claim_status_account)?,
                    status: Status::Unclaimed,
                });
                if let (Some(amount), Some(cs)) =
                    (l.priority_fee_amount, l.priority_fee_claim_status_account)
                    && amount > 0
                {
                    out.push(Leaf {
                        claimant,
                        epoch,
                        amount,
                        claim_status: Pubkey::from_str(&cs)?,
                        status: Status::Unclaimed,
                    });
                }
            }
        }
    }
    let keys: Vec<Pubkey> = out.iter().map(|l| l.claim_status).collect();
    let mut exists = Vec::with_capacity(keys.len());
    for chunk in keys.chunks(100) {
        exists.extend(
            rpc.get_multiple_accounts(chunk)?
                .into_iter()
                .map(|a| a.is_some()),
        );
    }
    for (leaf, claimed) in out.iter_mut().zip(exists) {
        leaf.status = if claimed {
            Status::Claimed
        } else if leaf.amount < CLAIM_FLOOR {
            Status::BelowFloor
        } else if leaf.epoch + 1 >= current {
            Status::Pending
        } else {
            Status::Unclaimed
        };
    }
    Ok(out)
}
