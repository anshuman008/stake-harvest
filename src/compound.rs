//! Compounding idle SOL with only the stake authority.
//!
//! `MoveLamports`, `DelegateStake` and `MoveStake` all need just the stake authority, so a
//! keeper can compound without ever holding the withdraw key. Each stake account gets one
//! reusable helper account, and one transaction per epoch does the whole cycle:
//!
//! ```text
//! MoveStake     helper → main     (last epoch's batch, now fully active; helper empties)
//! MoveLamports  main   → helper   (idle SOL in main)
//! DelegateStake helper            (same validator; activates over the epoch boundary)
//! ```
//!
//! The helper has the same authorities and lockup as the main account, which is what
//! MoveStake/MoveLamports require. Because nothing is withdrawn, this also works for
//! accounts under lockup, where `harvest` can't.

use crate::chain::{StakeAcct, sol};
use solana_sdk::{instruction::Instruction, pubkey::Pubkey};
use solana_stake_interface::{
    instruction as stake_ix, program::ID as STAKE_PROGRAM, stake_history::StakeHistory,
    state::Authorized,
};

pub fn helper_seed(main: &Pubkey) -> String {
    format!("cp-{}", &main.to_string()[..20])
}

/// Derived from the stake authority, which creates and funds it.
pub fn helper_address(staker: &Pubkey, main: &Pubkey) -> Pubkey {
    Pubkey::create_with_seed(staker, &helper_seed(main), &STAKE_PROGRAM)
        .expect("seed is short and ascii")
}

pub struct Ctx<'a> {
    pub staker: Pubkey,
    pub epoch: u64,
    pub history: &'a StakeHistory,
    pub rent: u64,
    pub min_delegation: u64,
}

pub struct Plan {
    pub main: Pubkey,
    pub helper: Pubkey,
    pub voter: Pubkey,
    pub create_helper: bool,
    /// Stake moved from the helper back into the main account.
    pub moved_back: u64,
    /// Idle SOL moved into the helper and delegated this epoch.
    pub restaked: u64,
    pub note: Option<String>,
    pub instructions: Vec<Instruction>,
}

pub enum Outcome {
    Act(Plan),
    Wait { main: Pubkey, reason: String },
}

pub fn plan(main: &StakeAcct, helper: Option<&StakeAcct>, ctx: &Ctx) -> Outcome {
    let wait = |reason: String| Outcome::Wait {
        main: main.pubkey,
        reason,
    };
    let Some(d) = main.delegation.as_ref().filter(|_| main.is_staking()) else {
        return wait("not staking".into());
    };
    if main.staker != ctx.staker {
        return wait(format!("stake authority is {}", main.staker));
    }
    // MoveLamports and MoveStake both need the main account fully active.
    if !main.fully_active(ctx.epoch, ctx.history) {
        return wait("still activating; compounds once fully active".into());
    }
    let helper_pk = helper_address(&ctx.staker, &main.pubkey);
    let free_main = main.withdrawable(ctx.rent);

    let mut instructions = Vec::new();
    let (moved_back, carry, create_helper) = match helper {
        None => (0, 0, true),
        Some(h) if h.fully_inactive(ctx.epoch, ctx.history) => {
            (0, h.lamports.saturating_sub(h.rent.max(ctx.rent)), false)
        }
        Some(h) if h.fully_active(ctx.epoch, ctx.history) => {
            let hd = h.delegation.as_ref().expect("active means delegated");
            if hd.voter != d.voter {
                return wait(format!(
                    "helper {helper_pk} is on validator {} but the account moved to {}; \
                     deactivate the helper and let it empty",
                    hd.voter, d.voter
                ));
            }
            instructions.push(stake_ix::move_stake(
                &helper_pk,
                &main.pubkey,
                &ctx.staker,
                hd.stake,
            ));
            // Anything above the helper's stake (rent aside) stays in it and is restaked.
            let left = h.lamports - hd.stake;
            (hd.stake, left.saturating_sub(h.rent.max(ctx.rent)), false)
        }
        Some(h) if h.is_staking() => {
            return wait(format!(
                "helper {} SOL still activating; moves into the account next epoch",
                sol(h.delegated())
            ));
        }
        Some(_) => return wait(format!("helper {helper_pk} is deactivating")),
    };

    let restake = free_main + carry;
    if restake < ctx.min_delegation {
        let note = if restake == 0 {
            "no idle SOL yet".to_string()
        } else {
            format!(
                "{} SOL idle, needs {} SOL (minimum delegation) to restake; accumulating",
                sol(restake),
                sol(ctx.min_delegation)
            )
        };
        if instructions.is_empty() {
            return wait(note);
        }
        return Outcome::Act(Plan {
            main: main.pubkey,
            helper: helper_pk,
            voter: d.voter,
            create_helper: false,
            moved_back,
            restaked: 0,
            note: Some(note),
            instructions,
        });
    }

    if create_helper {
        instructions.extend(stake_ix::create_account_with_seed(
            &ctx.staker,
            &helper_pk,
            &ctx.staker,
            &helper_seed(&main.pubkey),
            &Authorized {
                staker: main.staker,
                withdrawer: main.withdrawer,
            },
            &main.lockup,
            ctx.rent,
        ));
    }
    if free_main > 0 {
        instructions.push(stake_ix::move_lamports(
            &main.pubkey,
            &helper_pk,
            &ctx.staker,
            free_main,
        ));
    }
    instructions.push(stake_ix::delegate_stake(&helper_pk, &ctx.staker, &d.voter));
    Outcome::Act(Plan {
        main: main.pubkey,
        helper: helper_pk,
        voter: d.voter,
        create_helper,
        moved_back,
        restaked: restake,
        note: None,
        instructions,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chain::Delegation;
    use solana_stake_interface::{stake_history::StakeHistoryEntry, state::Lockup};

    const SOL: u64 = 1_000_000_000;
    const RENT: u64 = 2_282_880;
    const EPOCH: u64 = 1104;

    fn history() -> StakeHistory {
        // A big, steady cluster: small stakes fully (de)activate in one epoch. The cluster's
        // activating/deactivating totals must include ours, as they would on a real chain.
        let mut h = StakeHistory::default();
        for e in (EPOCH - 20..EPOCH).rev() {
            h.add(
                e,
                StakeHistoryEntry {
                    effective: 400_000_000 * SOL,
                    activating: 1_000 * SOL,
                    deactivating: 1_000 * SOL,
                },
            );
        }
        h
    }

    fn stake(
        pubkey: Pubkey,
        staker: Pubkey,
        voter: Pubkey,
        stake: u64,
        idle: u64,
        act: u64,
    ) -> StakeAcct {
        StakeAcct {
            pubkey,
            lamports: stake + RENT + idle,
            rent: RENT,
            staker,
            withdrawer: Pubkey::new_unique(),
            lockup: Lockup::default(),
            delegation: Some(Delegation {
                voter,
                stake,
                activation_epoch: act,
                deactivation_epoch: u64::MAX,
            }),
        }
    }

    fn ctx<'a>(staker: Pubkey, h: &'a StakeHistory) -> Ctx<'a> {
        Ctx {
            staker,
            epoch: EPOCH,
            history: h,
            rent: RENT,
            min_delegation: SOL,
        }
    }

    fn names(p: &Plan) -> Vec<u8> {
        // first byte of bincode-encoded StakeInstruction tag, or 255 for system program
        p.instructions
            .iter()
            .map(|ix| {
                if ix.program_id == STAKE_PROGRAM {
                    ix.data[0]
                } else {
                    255
                }
            })
            .collect()
    }
    const INITIALIZE: u8 = 0;
    const DELEGATE: u8 = 2;
    const MOVE_STAKE: u8 = 16;
    const MOVE_LAMPORTS: u8 = 17;

    #[test]
    fn first_run_creates_helper_moves_and_delegates() {
        let (s, v, h) = (Pubkey::new_unique(), Pubkey::new_unique(), history());
        let main = stake(Pubkey::new_unique(), s, v, 100 * SOL, 3 * SOL / 2, 1);
        let Outcome::Act(p) = plan(&main, None, &ctx(s, &h)) else {
            panic!("should act")
        };
        assert!(p.create_helper);
        assert_eq!(p.restaked, 3 * SOL / 2);
        assert_eq!(names(&p), vec![255, INITIALIZE, MOVE_LAMPORTS, DELEGATE]);
        assert_eq!(p.helper, helper_address(&s, &main.pubkey));
    }

    #[test]
    fn below_minimum_waits_without_transactions() {
        let (s, v, h) = (Pubkey::new_unique(), Pubkey::new_unique(), history());
        let main = stake(Pubkey::new_unique(), s, v, 100 * SOL, SOL / 2, 1);
        assert!(matches!(
            plan(&main, None, &ctx(s, &h)),
            Outcome::Wait { .. }
        ));
    }

    #[test]
    fn active_helper_moves_back_then_restakes_in_one_tx() {
        let (s, v, h) = (Pubkey::new_unique(), Pubkey::new_unique(), history());
        let main = stake(Pubkey::new_unique(), s, v, 100 * SOL, 2 * SOL, 1);
        let helper = stake(
            helper_address(&s, &main.pubkey),
            s,
            v,
            3 * SOL / 2,
            SOL / 10,
            EPOCH - 1,
        );
        let Outcome::Act(p) = plan(&main, Some(&helper), &ctx(s, &h)) else {
            panic!("should act")
        };
        assert_eq!(p.moved_back, 3 * SOL / 2);
        // MEV that landed in the helper while it was active is restaked too.
        assert_eq!(p.restaked, 2 * SOL + SOL / 10);
        assert_eq!(names(&p), vec![MOVE_STAKE, MOVE_LAMPORTS, DELEGATE]);
        assert!(!p.create_helper);
    }

    #[test]
    fn active_helper_moves_back_even_when_new_idle_is_small() {
        let (s, v, h) = (Pubkey::new_unique(), Pubkey::new_unique(), history());
        let main = stake(Pubkey::new_unique(), s, v, 100 * SOL, SOL / 5, 1);
        let helper = stake(
            helper_address(&s, &main.pubkey),
            s,
            v,
            3 * SOL / 2,
            0,
            EPOCH - 1,
        );
        let Outcome::Act(p) = plan(&main, Some(&helper), &ctx(s, &h)) else {
            panic!("should act")
        };
        assert_eq!((p.moved_back, p.restaked), (3 * SOL / 2, 0));
        assert_eq!(names(&p), vec![MOVE_STAKE]);
        assert!(p.note.unwrap().contains("accumulating"));
    }

    #[test]
    fn activating_helper_waits() {
        let (s, v, h) = (Pubkey::new_unique(), Pubkey::new_unique(), history());
        let main = stake(Pubkey::new_unique(), s, v, 100 * SOL, 2 * SOL, 1);
        let helper = stake(
            helper_address(&s, &main.pubkey),
            s,
            v,
            3 * SOL / 2,
            0,
            EPOCH,
        );
        assert!(matches!(
            plan(&main, Some(&helper), &ctx(s, &h)),
            Outcome::Wait { .. }
        ));
    }

    #[test]
    fn needs_the_stake_authority_and_a_fully_active_account() {
        let (s, v, h) = (Pubkey::new_unique(), Pubkey::new_unique(), history());
        let main = stake(Pubkey::new_unique(), s, v, 100 * SOL, 2 * SOL, 1);
        assert!(matches!(
            plan(&main, None, &ctx(Pubkey::new_unique(), &h)),
            Outcome::Wait { .. }
        ));
        let fresh = stake(Pubkey::new_unique(), s, v, 100 * SOL, 2 * SOL, EPOCH);
        assert!(matches!(
            plan(&fresh, None, &ctx(s, &h)),
            Outcome::Wait { .. }
        ));
    }

    #[test]
    fn helper_copies_authorities_and_lockup() {
        let (s, v, h) = (Pubkey::new_unique(), Pubkey::new_unique(), history());
        let mut main = stake(Pubkey::new_unique(), s, v, 100 * SOL, 2 * SOL, 1);
        main.lockup = Lockup {
            unix_timestamp: i64::MAX,
            epoch: 0,
            custodian: Pubkey::new_unique(),
        };
        let Outcome::Act(p) = plan(&main, None, &ctx(s, &h)) else {
            panic!("locked accounts still compound")
        };
        let init = &p.instructions[1];
        let expected = bincode::serialize(
            &solana_stake_interface::instruction::StakeInstruction::Initialize(
                Authorized {
                    staker: main.staker,
                    withdrawer: main.withdrawer,
                },
                main.lockup,
            ),
        )
        .unwrap();
        assert_eq!(init.data, expected);
    }
}
