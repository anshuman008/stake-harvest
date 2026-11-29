//! Planning harvest and merge transactions.
//!
//! harvest: withdraw idle lamports from every staking account on the same validator
//!          (same authorities), and in the same transaction create one new stake
//!          account from them and delegate it to that validator.
//! merge:   once the new account is fully active, fold it back into the original
//!          account so harvesting doesn't leave a trail of small accounts.
//!
//! New accounts are derived with `create_with_seed(withdrawer, "hv<epoch>.<n>-<target>")`,
//! so `merge` only ever touches accounts this tool created.

use crate::chain::StakeAcct;
use solana_sdk::{instruction::Instruction, pubkey::Pubkey};
use solana_stake_interface::{
    instruction as stake_ix,
    program::ID as STAKE_PROGRAM,
    state::{Authorized, Lockup},
};
use std::collections::BTreeMap;

/// Withdraw instructions per transaction. Measured on mainnet: 9 sources = 1,107 bytes and
/// each source adds ~52, so 10 stays under the 1,232-byte limit even with a priority-fee
/// instruction.
const MAX_SOURCES_PER_TX: usize = 10;
/// Harvest transactions per validator per run. `merge` searches exactly this many seeds,
/// so the two must agree; anything beyond is picked up on the next run.
const MAX_CHUNKS: usize = 10;

pub fn seed(epoch: u64, chunk: usize, target: &Pubkey) -> String {
    format!("hv{epoch}.{chunk}-{}", &target.to_string()[..8])
}

pub fn derive(withdrawer: &Pubkey, seed: &str) -> Pubkey {
    Pubkey::create_with_seed(withdrawer, seed, &STAKE_PROGRAM).expect("seed is short and ascii")
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct GroupKey {
    voter: Pubkey,
    staker: Pubkey,
    withdrawer: Pubkey,
}

/// Accounts that can be merged with each other: same validator, same authorities.
fn groups<'a>(
    accts: impl Iterator<Item = &'a StakeAcct>,
) -> BTreeMap<GroupKey, Vec<&'a StakeAcct>> {
    let mut g: BTreeMap<GroupKey, Vec<&StakeAcct>> = BTreeMap::new();
    for a in accts {
        if let Some(d) = &a.delegation {
            g.entry(GroupKey {
                voter: d.voter,
                staker: a.staker,
                withdrawer: a.withdrawer,
            })
            .or_default()
            .push(a);
        }
    }
    g
}

pub struct Planned {
    pub voter: Pubkey,
    pub sources: Vec<(Pubkey, u64)>,
    /// None for --withdraw-only.
    pub new_account: Option<(Pubkey, String)>,
    pub lamports: u64,
    pub instructions: Vec<Instruction>,
}

pub struct Skipped {
    pub voter: Pubkey,
    pub lamports: u64,
    pub reason: String,
}

pub struct HarvestParams<'a> {
    pub withdrawer: Pubkey,
    pub staker_signer: Option<Pubkey>,
    pub epoch: u64,
    pub rent: u64,
    pub min_delegation: u64,
    pub withdraw_only: bool,
    pub only: &'a [Pubkey],
}

pub fn plan_harvest(accts: &[StakeAcct], p: &HarvestParams) -> (Vec<Planned>, Vec<Skipped>) {
    let mut planned = Vec::new();
    let mut skipped = Vec::new();
    let eligible = accts.iter().filter(|a| {
        a.withdrawer == p.withdrawer
            && a.is_staking()
            && a.withdrawable(p.rent) > 0
            && (p.only.is_empty() || p.only.contains(&a.pubkey))
    });
    for (key, members) in groups(eligible) {
        let (locked, mut open): (Vec<&StakeAcct>, Vec<&StakeAcct>) =
            members.into_iter().partition(|a| a.locked(p.epoch));
        if !locked.is_empty() {
            skipped.push(Skipped {
                voter: key.voter,
                lamports: locked.iter().map(|a| a.withdrawable(p.rent)).sum(),
                reason: format!(
                    "{} account(s) under lockup; withdrawing needs the custodian",
                    locked.len()
                ),
            });
        }
        if open.is_empty() {
            continue;
        }
        open.sort_by_key(|a| std::cmp::Reverse(a.withdrawable(p.rent)));
        let target = all_delegated_target(accts, &key);
        let capacity = MAX_SOURCES_PER_TX * MAX_CHUNKS;
        if open.len() > capacity {
            let rest = open.split_off(capacity);
            skipped.push(Skipped {
                voter: key.voter,
                lamports: rest.iter().map(|a| a.withdrawable(p.rent)).sum(),
                reason: format!(
                    "{} more account(s); run harvest again after this batch",
                    rest.len()
                ),
            });
        }
        for (chunk_no, chunk) in open.chunks(MAX_SOURCES_PER_TX).enumerate() {
            let lamports: u64 = chunk.iter().map(|a| a.withdrawable(p.rent)).sum();
            let sources: Vec<(Pubkey, u64)> = chunk
                .iter()
                .map(|a| (a.pubkey, a.withdrawable(p.rent)))
                .collect();
            let mut ixs: Vec<Instruction> = chunk
                .iter()
                .map(|a| {
                    stake_ix::withdraw(
                        &a.pubkey,
                        &p.withdrawer,
                        &p.withdrawer,
                        a.withdrawable(p.rent),
                        None,
                    )
                })
                .collect();
            if p.withdraw_only {
                planned.push(Planned {
                    voter: key.voter,
                    sources,
                    new_account: None,
                    lamports,
                    instructions: ixs,
                });
                continue;
            }
            let need = p.rent + p.min_delegation;
            if lamports < need {
                skipped.push(Skipped {
                    voter: key.voter,
                    lamports,
                    reason: format!(
                        "below the {} SOL minimum for a new stake account (minimum delegation + rent); \
                         let it accumulate, or use --withdraw-only",
                        crate::chain::sol(need)
                    ),
                });
                continue;
            }
            if key.staker != p.withdrawer && p.staker_signer != Some(key.staker) {
                skipped.push(Skipped {
                    voter: key.voter,
                    lamports,
                    reason: format!(
                        "stake authority {} must sign the delegation; pass --staker",
                        key.staker
                    ),
                });
                continue;
            }
            let seed = seed(p.epoch, chunk_no, &target);
            let new_account = derive(&p.withdrawer, &seed);
            ixs.extend(stake_ix::create_account_with_seed_and_delegate_stake(
                &p.withdrawer,
                &new_account,
                &p.withdrawer,
                &seed,
                &key.voter,
                &Authorized {
                    staker: key.staker,
                    withdrawer: key.withdrawer,
                },
                &Lockup::default(),
                lamports,
            ));
            planned.push(Planned {
                voter: key.voter,
                sources,
                new_account: Some((new_account, seed)),
                lamports,
                instructions: ixs,
            });
        }
    }
    (planned, skipped)
}

/// Merge target for a group: its largest delegated account.
fn all_delegated_target(accts: &[StakeAcct], key: &GroupKey) -> Pubkey {
    accts
        .iter()
        .filter(|a| a.staker == key.staker && a.withdrawer == key.withdrawer && a.is_staking())
        .filter(|a| a.delegation.as_ref().is_some_and(|d| d.voter == key.voter))
        .max_by_key(|a| a.delegated())
        .map(|a| a.pubkey)
        .expect("group is non-empty")
}

pub struct PlannedMerge {
    pub voter: Pubkey,
    pub destination: Pubkey,
    pub source: Pubkey,
    pub lamports: u64,
    pub rent_returned: u64,
    pub staker: Pubkey,
    pub instructions: Vec<Instruction>,
}

/// Find accounts this tool created (by seed) and pair each with the account it should merge into.
pub fn plan_merge(accts: &[StakeAcct], withdrawer: &Pubkey) -> Vec<PlannedMerge> {
    let mut out = Vec::new();
    let mine = accts
        .iter()
        .filter(|a| a.withdrawer == *withdrawer && a.is_staking());
    for (key, members) in groups(mine) {
        for src in &members {
            let act = src.delegation.as_ref().map_or(0, |d| d.activation_epoch);
            // The harvest may have landed one epoch after it was planned.
            let found = members
                .iter()
                .filter(|dst| dst.pubkey != src.pubkey)
                .find(|dst| {
                    [act, act.saturating_sub(1)].iter().any(|&e| {
                        (0..MAX_CHUNKS)
                            .any(|n| derive(withdrawer, &seed(e, n, &dst.pubkey)) == src.pubkey)
                    })
                });
            if let Some(dst) = found {
                // Merging two active accounts adds only the source's *stake* to the
                // destination; the source's rent reserve would become idle dust there.
                // Withdraw it back to the wallet in the same transaction.
                let freed = src.lamports - src.delegated();
                let mut instructions = stake_ix::merge(&dst.pubkey, &src.pubkey, &key.staker);
                if freed > 0 {
                    instructions.push(stake_ix::withdraw(
                        &dst.pubkey,
                        withdrawer,
                        withdrawer,
                        freed,
                        None,
                    ));
                }
                out.push(PlannedMerge {
                    voter: key.voter,
                    destination: dst.pubkey,
                    source: src.pubkey,
                    lamports: src.lamports,
                    rent_returned: freed,
                    staker: key.staker,
                    instructions,
                });
            }
        }
    }
    out
}
