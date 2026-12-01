//! Jito MEV owed to stake accounts (Kobe API) and whether each leaf was claimed.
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
pub const TIP_DISTRIBUTION_PROGRAM: &str = "4R3gSG8BpU4t19KYj8CfnbtRpnT8gtk4dvTHxVRwc2r7";
/// Leaves under this are in the merkle tree but Jito's claim bot skips them.
pub const CLAIM_FLOOR: u64 = 5_000;
/// TipDistributionAccount: discriminator(8) + vote(32) + upload authority(32), then
/// `Option<MerkleRoot>`; its tag byte is 1 once the epoch's tree is uploaded.
const MERKLE_ROOT_TAG_OFFSET: usize = 72;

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

pub struct Kobe {
    http: reqwest::blocking::Client,
}

impl Kobe {
    pub fn new() -> Result<Self> {
        Ok(Self {
            http: reqwest::blocking::Client::builder()
                .user_agent(concat!("stake-harvest/", env!("CARGO_PKG_VERSION")))
                .timeout(std::time::Duration::from_secs(60))
                .build()?,
        })
    }

    fn query(&self, params: &[(&str, String)]) -> Result<Vec<KobeLeaf>> {
        let page: KobePage = self
            .http
            .get(KOBE)
            .query(params)
            .send()
            .and_then(|r| r.error_for_status())
            .and_then(|r| r.json())
            .context("Kobe staker_rewards")?;
        Ok(page.rewards)
    }

    /// Leaves (MEV and priority-fee share) for every account with this stake authority.
    pub fn by_authority(&self, authority: &Pubkey, epoch: u64) -> Result<Vec<Leaf>> {
        let rows = self.query(&[
            ("stake_authority", authority.to_string()),
            ("epoch", epoch.to_string()),
            ("limit", "10000".into()),
        ])?;
        let mut out = Vec::new();
        // Kobe answers per stake authority; it reports the epoch it was asked for.
        for l in rows.into_iter().filter(|l| l.epoch == epoch) {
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
        Ok(out)
    }

    /// Whether Kobe has indexed this validator's tree for `epoch` at all. Used to tell
    /// "this account has no leaf" apart from "Kobe hasn't caught up yet".
    pub fn has_validator(&self, vote: &Pubkey, epoch: u64) -> Result<bool> {
        let rows = self.query(&[
            ("validator_vote_account", vote.to_string()),
            ("epoch", epoch.to_string()),
            ("limit", "1".into()),
        ])?;
        Ok(rows.iter().any(|l| l.epoch == epoch))
    }
}

/// Fill in `status` from on-chain ClaimStatus accounts.
pub fn resolve(rpc: &RpcClient, leaves: &mut [Leaf], current: u64) -> Result<()> {
    let keys: Vec<Pubkey> = leaves.iter().map(|l| l.claim_status).collect();
    let mut exists = Vec::with_capacity(keys.len());
    for chunk in keys.chunks(100) {
        exists.extend(
            rpc.get_multiple_accounts(chunk)?
                .into_iter()
                .map(|a| a.is_some()),
        );
    }
    for (leaf, claimed) in leaves.iter_mut().zip(exists) {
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
    Ok(())
}

/// Leaves for every stake account whose stake authority is in `authorities`,
/// for tree epochs `[current - epochs, current - 1]`.
pub fn leaves(
    rpc: &RpcClient,
    authorities: &BTreeSet<Pubkey>,
    current: u64,
    epochs: u64,
) -> Result<Vec<Leaf>> {
    let kobe = Kobe::new()?;
    let mut out = Vec::new();
    for authority in authorities {
        for epoch in current.saturating_sub(epochs)..current {
            out.extend(kobe.by_authority(authority, epoch)?);
        }
    }
    resolve(rpc, &mut out, current)?;
    Ok(out)
}

pub fn tip_distribution_account(vote: &Pubkey, epoch: u64) -> Pubkey {
    let program = Pubkey::from_str(TIP_DISTRIBUTION_PROGRAM).expect("valid program id");
    Pubkey::find_program_address(
        &[
            b"TIP_DISTRIBUTION_ACCOUNT",
            vote.as_ref(),
            &epoch.to_le_bytes(),
        ],
        &program,
    )
    .0
}

pub enum Root {
    /// No tip distribution account: the validator wasn't running Jito that epoch.
    NoTipAccount,
    NotUploaded,
    Uploaded,
}

pub fn root_status(data: Option<&[u8]>) -> Root {
    match data {
        None => Root::NoTipAccount,
        Some(d) if d.get(MERKLE_ROOT_TAG_OFFSET) == Some(&1) => Root::Uploaded,
        Some(_) => Root::NotUploaded,
    }
}
