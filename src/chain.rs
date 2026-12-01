//! Reading native stake accounts and the network facts needed to price idle SOL.

use anyhow::{Context, Result};
use solana_account_decoder_client_types::UiAccountEncoding;
use solana_rpc_client::rpc_client::RpcClient;
use solana_rpc_client_api::{
    config::{RpcAccountInfoConfig, RpcProgramAccountsConfig},
    filter::{Memcmp, RpcFilterType},
};
use solana_sdk::pubkey::Pubkey;
use solana_stake_interface::{
    stake_history::StakeHistory,
    state::{Delegation as RawDelegation, Lockup, StakeActivationStatus, StakeStateV2},
};
use std::collections::BTreeMap;
use std::str::FromStr;
use std::time::{SystemTime, UNIX_EPOCH};

pub const STAKE_ACCOUNT_SIZE: u64 = StakeStateV2::size_of() as u64;
const STAKE_HISTORY_SYSVAR: &str = "SysvarStakeHistory1111111111111111111111111";
const STAKER_OFFSET: usize = 12;
const WITHDRAWER_OFFSET: usize = 44;

#[derive(Clone, Debug)]
pub struct Delegation {
    pub voter: Pubkey,
    pub stake: u64,
    pub activation_epoch: u64,
    pub deactivation_epoch: u64,
}

#[derive(Clone, Debug)]
pub struct StakeAcct {
    pub pubkey: Pubkey,
    pub lamports: u64,
    pub rent: u64,
    pub staker: Pubkey,
    pub withdrawer: Pubkey,
    pub lockup: Lockup,
    pub delegation: Option<Delegation>,
}

impl StakeAcct {
    /// Delegated and not deactivating: the stake is earning, so anything above it is idle.
    pub fn is_staking(&self) -> bool {
        matches!(&self.delegation, Some(d) if d.deactivation_epoch == u64::MAX)
    }

    /// Lamports above delegated stake + rent reserve in an account that is still staking.
    /// This is exactly what the stake program lets the withdraw authority take out
    /// without deactivating.
    pub fn idle(&self) -> u64 {
        match &self.delegation {
            Some(d) if self.is_staking() => self
                .lamports
                .saturating_sub(d.stake)
                .saturating_sub(self.rent),
            _ => 0,
        }
    }

    /// What the stake program will actually release: it reserves rent at the *current*
    /// rate (stake program 5.x), which can differ from the rent stored in the account.
    pub fn withdrawable(&self, rent_now: u64) -> u64 {
        match &self.delegation {
            Some(d) if self.is_staking() => self
                .lamports
                .saturating_sub(d.stake)
                .saturating_sub(self.rent.max(rent_now)),
            _ => 0,
        }
    }

    pub fn delegated(&self) -> u64 {
        self.delegation
            .as_ref()
            .filter(|_| self.is_staking())
            .map_or(0, |d| d.stake)
    }

    pub fn state(&self, epoch: u64) -> &'static str {
        match &self.delegation {
            None => "undelegated",
            Some(d) if d.deactivation_epoch == u64::MAX && d.activation_epoch >= epoch => {
                "activating"
            }
            Some(d) if d.deactivation_epoch == u64::MAX => "active",
            Some(d) if d.deactivation_epoch >= epoch => "deactivating",
            Some(_) => "inactive",
        }
    }

    pub fn locked(&self, epoch: u64) -> bool {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64);
        self.lockup.unix_timestamp > now || self.lockup.epoch > epoch
    }

    /// Warmup/cooldown status at `epoch`, exactly as the stake program computes it.
    pub fn activation(&self, epoch: u64, history: &StakeHistory) -> StakeActivationStatus {
        match &self.delegation {
            None => StakeActivationStatus::default(),
            Some(d) => RawDelegation {
                voter_pubkey: d.voter,
                stake: d.stake,
                activation_epoch: d.activation_epoch,
                deactivation_epoch: d.deactivation_epoch,
                ..RawDelegation::default()
            }
            // Stake program 5.x applies the reduced warmup/cooldown rate to every epoch.
            .stake_activating_and_deactivating(epoch, history, Some(0)),
        }
    }

    /// Stake that counted (and so earned inflation and Jito MEV) during `epoch`.
    pub fn effective(&self, epoch: u64, history: &StakeHistory) -> u64 {
        self.activation(epoch, history).effective
    }

    /// What MoveStake / MoveLamports / Merge call `FullyActive`.
    pub fn fully_active(&self, epoch: u64, history: &StakeHistory) -> bool {
        let s = self.activation(epoch, history);
        self.is_staking() && s.activating == 0 && s.effective == self.delegated()
    }

    /// No stake left in any state: what those instructions call `Inactive`.
    pub fn fully_inactive(&self, epoch: u64, history: &StakeHistory) -> bool {
        let s = self.activation(epoch, history);
        s.effective == 0 && s.activating == 0 && s.deactivating == 0
    }
}

pub fn stake_history(rpc: &RpcClient) -> Result<StakeHistory> {
    let account = rpc
        .get_account(&Pubkey::from_str(STAKE_HISTORY_SYSVAR)?)
        .context("reading the StakeHistory sysvar")?;
    Ok(bincode::deserialize(&account.data)?)
}

pub fn stake_account(rpc: &RpcClient, pubkey: &Pubkey) -> Result<StakeAcct> {
    let a = rpc
        .get_account(pubkey)
        .with_context(|| format!("stake account {pubkey}"))?;
    anyhow::ensure!(
        a.owner == solana_stake_interface::program::ID,
        "{pubkey} is not a stake account"
    );
    decode(*pubkey, a.lamports, &a.data)
        .with_context(|| format!("{pubkey} is not an initialized stake account"))
}

pub fn decode(pubkey: Pubkey, lamports: u64, data: &[u8]) -> Option<StakeAcct> {
    let state: StakeStateV2 = bincode::deserialize(data).ok()?;
    let (meta, delegation) = match state {
        StakeStateV2::Initialized(meta) => (meta, None),
        StakeStateV2::Stake(meta, stake, _) => {
            let d = stake.delegation;
            (
                meta,
                Some(Delegation {
                    voter: d.voter_pubkey,
                    stake: d.stake,
                    activation_epoch: d.activation_epoch,
                    deactivation_epoch: d.deactivation_epoch,
                }),
            )
        }
        _ => return None,
    };
    Some(StakeAcct {
        pubkey,
        lamports,
        rent: meta.rent_exempt_reserve,
        staker: meta.authorized.staker,
        withdrawer: meta.authorized.withdrawer,
        lockup: meta.lockup,
        delegation,
    })
}

#[allow(deprecated)] // the ui_ variant returns encoded data we'd only decode again
fn by_authority(rpc: &RpcClient, wallet: &Pubkey, offset: usize) -> Result<Vec<StakeAcct>> {
    let config = RpcProgramAccountsConfig {
        filters: Some(vec![
            RpcFilterType::DataSize(STAKE_ACCOUNT_SIZE),
            RpcFilterType::Memcmp(Memcmp::new_base58_encoded(offset, wallet.as_ref())),
        ]),
        account_config: RpcAccountInfoConfig {
            encoding: Some(UiAccountEncoding::Base64),
            ..RpcAccountInfoConfig::default()
        },
        with_context: None,
        sort_results: None,
    };
    let accounts = rpc
        .get_program_accounts_with_config(&solana_stake_interface::program::ID, config)
        .context("getProgramAccounts on the stake program failed (some public RPCs disable it; pass --url)")?;
    Ok(accounts
        .into_iter()
        .filter_map(|(pk, a)| decode(pk, a.lamports, &a.data))
        .collect())
}

/// Every stake account where `wallet` is the withdraw authority or the stake authority.
pub fn stake_accounts(rpc: &RpcClient, wallet: &Pubkey) -> Result<Vec<StakeAcct>> {
    let mut all = BTreeMap::new();
    for offset in [WITHDRAWER_OFFSET, STAKER_OFFSET] {
        for a in by_authority(rpc, wallet, offset)? {
            all.insert(a.pubkey, a);
        }
    }
    Ok(all.into_values().collect())
}

/// Annual staking yield, measured from the last inflation reward of the largest
/// active account, compounded over the real epoch length (slot time varies).
pub struct Yield {
    pub apy: f64,
    pub source: &'static str,
}

pub fn staking_yield(rpc: &RpcClient, accts: &[StakeAcct], epoch: u64) -> Yield {
    let epochs_per_year = epochs_per_year(rpc).unwrap_or(365.25 * 86400.0 / (432_000.0 * 0.4));
    let probe = accts
        .iter()
        .filter(|a| a.is_staking())
        .filter(|a| {
            a.delegation
                .as_ref()
                .is_some_and(|d| d.activation_epoch + 2 < epoch)
        })
        .max_by_key(|a| a.delegated());
    if let Some(a) = probe
        && let Ok(rewards) = rpc.get_inflation_reward(&[a.pubkey], Some(epoch - 1))
        && let Some(Some(r)) = rewards.first()
        && a.delegated() > r.amount
        && r.amount > 0
    {
        let per_epoch = r.amount as f64 / (a.delegated() - r.amount) as f64;
        let apy = (1.0 + per_epoch).powf(epochs_per_year) - 1.0;
        // Test clusters with tiny epochs produce nonsense; only trust a plausible number.
        if apy.is_finite() && (0.0..0.5).contains(&apy) {
            return Yield {
                apy,
                source: "your last inflation reward",
            };
        }
    }
    Yield {
        apy: 0.06,
        source: "assumed",
    }
}

fn epochs_per_year(rpc: &RpcClient) -> Option<f64> {
    let samples = rpc.get_recent_performance_samples(Some(30)).ok()?;
    let (slots, secs) = samples.iter().fold((0u64, 0u64), |(s, t), p| {
        (s + p.num_slots, t + p.sample_period_secs as u64)
    });
    if slots == 0 {
        return None;
    }
    let slots_per_epoch = rpc.get_epoch_schedule().ok()?.slots_per_epoch as f64;
    let slot_secs = secs as f64 / slots as f64;
    Some(365.25 * 86400.0 / (slots_per_epoch * slot_secs))
}

pub fn sol(lamports: u64) -> String {
    let whole = lamports / 1_000_000_000;
    let frac = (lamports % 1_000_000_000) / 100_000;
    let digits = whole.to_string();
    let mut grouped = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            grouped.push(',');
        }
        grouped.push(c);
    }
    format!("{grouped}.{frac:04}")
}

pub fn short(pk: &Pubkey) -> String {
    let s = pk.to_string();
    format!("{}…", &s[..8])
}
