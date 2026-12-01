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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chain::{Delegation, StakeAcct};

    const SOL: u64 = 1_000_000_000;
    const RENT: u64 = 2_282_880;

    fn acct(
        pubkey: Pubkey,
        wallet: Pubkey,
        voter: Pubkey,
        stake: u64,
        idle: u64,
        activation_epoch: u64,
    ) -> StakeAcct {
        StakeAcct {
            pubkey,
            lamports: stake + RENT + idle,
            rent: RENT,
            staker: wallet,
            withdrawer: wallet,
            lockup: Lockup::default(),
            delegation: Some(Delegation {
                voter,
                stake,
                activation_epoch,
                deactivation_epoch: u64::MAX,
            }),
        }
    }

    fn params(wallet: Pubkey) -> HarvestParams<'static> {
        HarvestParams {
            withdrawer: wallet,
            staker_signer: None,
            epoch: 1104,
            rent: RENT,
            min_delegation: SOL,
            withdraw_only: false,
            only: &[],
        }
    }

    #[test]
    fn seed_fits_and_is_deterministic() {
        let t = Pubkey::new_unique();
        // 10-digit epochs are ~27,000 years away at today's epoch length.
        let s = seed(9_999_999_999, MAX_CHUNKS - 1, &t);
        assert!(s.len() <= 32, "{s} is {} bytes", s.len());
        let w = Pubkey::new_unique();
        assert_eq!(
            derive(&w, &seed(1104, 0, &t)),
            derive(&w, &seed(1104, 0, &t))
        );
        assert_ne!(
            derive(&w, &seed(1104, 0, &t)),
            derive(&w, &seed(1105, 0, &t))
        );
    }

    #[test]
    fn withdrawable_reserves_the_larger_rent() {
        let a = acct(
            Pubkey::new_unique(),
            Pubkey::new_unique(),
            Pubkey::new_unique(),
            10 * SOL,
            SOL,
            1,
        );
        assert_eq!(a.idle(), SOL);
        assert_eq!(a.withdrawable(RENT), SOL);
        assert_eq!(a.withdrawable(RENT + 1000), SOL - 1000);
        assert_eq!(a.withdrawable(RENT - 1000), SOL);
    }

    #[test]
    fn deactivating_accounts_are_never_harvested() {
        let (w, v) = (Pubkey::new_unique(), Pubkey::new_unique());
        let mut a = acct(Pubkey::new_unique(), w, v, 10 * SOL, 2 * SOL, 1);
        a.delegation.as_mut().unwrap().deactivation_epoch = 1103;
        assert_eq!(a.idle(), 0);
        let (planned, skipped) = plan_harvest(&[a], &params(w));
        assert!(planned.is_empty() && skipped.is_empty());
    }

    #[test]
    fn pools_small_idle_on_one_validator_into_one_new_account() {
        let (w, v) = (Pubkey::new_unique(), Pubkey::new_unique());
        let big = acct(Pubkey::new_unique(), w, v, 50 * SOL, SOL / 2, 1);
        let small = acct(Pubkey::new_unique(), w, v, 5 * SOL, SOL * 6 / 10, 1);
        let (planned, skipped) = plan_harvest(&[big.clone(), small], &params(w));
        assert!(skipped.is_empty());
        assert_eq!(planned.len(), 1);
        let p = &planned[0];
        assert_eq!(p.lamports, SOL / 2 + SOL * 6 / 10);
        assert_eq!(p.sources.len(), 2);
        // Seeded off the largest account, so merge knows where it goes.
        let (new, seed_str) = p.new_account.clone().unwrap();
        assert_eq!(seed_str, seed(1104, 0, &big.pubkey));
        assert_eq!(new, derive(&w, &seed_str));
    }

    #[test]
    fn below_minimum_is_skipped_unless_withdraw_only() {
        let (w, v) = (Pubkey::new_unique(), Pubkey::new_unique());
        let a = acct(Pubkey::new_unique(), w, v, 10 * SOL, SOL / 2, 1);
        let (planned, skipped) = plan_harvest(std::slice::from_ref(&a), &params(w));
        assert!(planned.is_empty());
        assert_eq!(skipped.len(), 1);
        let mut p = params(w);
        p.withdraw_only = true;
        let (planned, _) = plan_harvest(&[a], &p);
        assert_eq!(planned.len(), 1);
        assert!(planned[0].new_account.is_none());
    }

    #[test]
    fn separate_staker_must_sign() {
        let (w, v, staker) = (
            Pubkey::new_unique(),
            Pubkey::new_unique(),
            Pubkey::new_unique(),
        );
        let mut a = acct(Pubkey::new_unique(), w, v, 10 * SOL, 2 * SOL, 1);
        a.staker = staker;
        let (planned, skipped) = plan_harvest(std::slice::from_ref(&a), &params(w));
        assert!(planned.is_empty() && skipped[0].reason.contains("--staker"));
        let mut p = params(w);
        p.staker_signer = Some(staker);
        assert_eq!(plan_harvest(&[a], &p).0.len(), 1);
    }

    #[test]
    fn chunks_respect_the_per_transaction_cap() {
        let (w, v) = (Pubkey::new_unique(), Pubkey::new_unique());
        let accts: Vec<_> = (0..MAX_SOURCES_PER_TX + 3)
            .map(|_| acct(Pubkey::new_unique(), w, v, 10 * SOL, SOL, 1))
            .collect();
        let (planned, _) = plan_harvest(&accts, &params(w));
        assert_eq!(planned.len(), 2);
        assert_eq!(planned[0].sources.len(), MAX_SOURCES_PER_TX);
        assert_ne!(
            planned[0].new_account.as_ref().unwrap().0,
            planned[1].new_account.as_ref().unwrap().0
        );
    }

    #[test]
    fn merge_finds_only_accounts_this_tool_created() {
        let (w, v) = (Pubkey::new_unique(), Pubkey::new_unique());
        let target = acct(Pubkey::new_unique(), w, v, 50 * SOL, 0, 1);
        let ours = acct(
            derive(&w, &seed(1104, 0, &target.pubkey)),
            w,
            v,
            2 * SOL,
            0,
            1104,
        );
        let landed_late = acct(
            derive(&w, &seed(1104, 1, &target.pubkey)),
            w,
            v,
            2 * SOL,
            0,
            1105,
        );
        let stranger = acct(Pubkey::new_unique(), w, v, 2 * SOL, 0, 1104);
        let merges = plan_merge(
            &[target.clone(), ours.clone(), landed_late.clone(), stranger],
            &w,
        );
        let mut sources: Vec<_> = merges.iter().map(|m| m.source).collect();
        sources.sort();
        let mut expected = vec![ours.pubkey, landed_late.pubkey];
        expected.sort();
        assert_eq!(sources, expected);
        assert!(
            merges
                .iter()
                .all(|m| m.destination == target.pubkey && m.rent_returned == RENT)
        );
    }

    #[test]
    fn batch_cap_matches_merge_search() {
        let (w, v) = (Pubkey::new_unique(), Pubkey::new_unique());
        let n = MAX_SOURCES_PER_TX * MAX_CHUNKS + 5;
        let accts: Vec<_> = (0..n)
            .map(|_| acct(Pubkey::new_unique(), w, v, 10 * SOL, SOL, 1))
            .collect();
        let (planned, skipped) = plan_harvest(&accts, &params(w));
        assert_eq!(planned.len(), MAX_CHUNKS);
        assert!(skipped[0].reason.contains("5 more"));
        // Every account harvest creates must be discoverable by merge.
        let mut after = accts.clone();
        for p in &planned {
            let (pk, _) = p.new_account.clone().unwrap();
            after.push(acct(pk, w, v, p.lamports - RENT, 0, 1104));
        }
        assert_eq!(plan_merge(&after, &w).len(), MAX_CHUNKS);
    }
}
