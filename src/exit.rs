//! Is it safe to close a stake account yet?
//!
//! Jito pays an epoch's MEV during the *next* epoch, by claiming into the stake account.
//! Deactivated stake becomes withdrawable at the start of that same next epoch, so an
//! owner who withdraws everything right away closes the account before Jito gets to it,
//! and the share expires. A stake account is safe to close once, for every recent epoch
//! in which its stake counted, the payout has landed or provably isn't coming.

use crate::chain::{StakeAcct, sol};
use crate::jito::{self, CLAIM_FLOOR, Kobe, Root, Status};
use anyhow::Result;
use solana_rpc_client::rpc_client::RpcClient;
use solana_stake_interface::stake_history::StakeHistory;

/// Jito claims finish within hours; three epochs back is plenty.
const LOOKBACK: u64 = 3;

#[derive(Debug, PartialEq)]
pub enum JitoEpoch {
    NotChecked,
    NoTipAccount,
    RootNotUploaded,
    NotIndexed,
    NoLeaf,
    Claimed(u64),
    BelowFloor(u64),
    Pending(u64),
}

impl JitoEpoch {
    pub fn safe(&self) -> bool {
        matches!(
            self,
            Self::NotChecked
                | Self::NoTipAccount
                | Self::NoLeaf
                | Self::Claimed(_)
                | Self::BelowFloor(_)
        )
    }

    pub fn describe(&self) -> String {
        match self {
            Self::NotChecked => "not mainnet: no Jito check".into(),
            Self::NoTipAccount => "validator had no Jito tip account: nothing owed".into(),
            Self::RootNotUploaded => "Jito hasn't published this epoch's tree yet".into(),
            Self::NotIndexed => "tree published, Kobe hasn't indexed it yet".into(),
            Self::NoLeaf => "no MEV owed to this account".into(),
            Self::Claimed(l) => format!("claimed {} SOL", sol(*l)),
            Self::BelowFloor(l) => format!(
                "{} SOL, below Jito's {CLAIM_FLOOR}-lamport floor: never paid",
                sol(*l)
            ),
            Self::Pending(l) => format!("{} SOL owed, not claimed yet", sol(*l)),
        }
    }
}

pub struct ExitStatus {
    pub epochs: Vec<(u64, JitoEpoch)>,
    /// Stake still counts this epoch, so this epoch's MEV is paid next epoch.
    pub earning_now: bool,
    pub withdrawable: bool,
}

impl ExitStatus {
    pub fn safe(&self) -> bool {
        !self.earning_now && self.epochs.iter().all(|(_, j)| j.safe())
    }
}

/// Classify one epoch from what's on chain and in Kobe. Pure, for tests.
pub fn classify(root: Root, leaves: &[jito::Leaf], indexed: bool) -> JitoEpoch {
    match root {
        Root::NoTipAccount => JitoEpoch::NoTipAccount,
        Root::NotUploaded => JitoEpoch::RootNotUploaded,
        Root::Uploaded if leaves.is_empty() && !indexed => JitoEpoch::NotIndexed,
        Root::Uploaded if leaves.is_empty() => JitoEpoch::NoLeaf,
        Root::Uploaded => {
            let owed = |s: Status| {
                leaves
                    .iter()
                    .filter(|l| l.status == s)
                    .map(|l| l.amount)
                    .sum::<u64>()
            };
            let pending = owed(Status::Pending) + owed(Status::Unclaimed);
            if pending > 0 {
                JitoEpoch::Pending(pending)
            } else if owed(Status::Claimed) > 0 {
                JitoEpoch::Claimed(owed(Status::Claimed))
            } else {
                JitoEpoch::BelowFloor(owed(Status::BelowFloor))
            }
        }
    }
}

pub fn check(
    rpc: &RpcClient,
    acct: &StakeAcct,
    epoch: u64,
    history: &StakeHistory,
    mainnet: bool,
) -> Result<ExitStatus> {
    let earning_now = acct.effective(epoch, history) > 0;
    let withdrawable =
        !acct.is_staking() && acct.fully_inactive(epoch, history) && !acct.locked(epoch);
    let counted: Vec<u64> = (epoch.saturating_sub(LOOKBACK)..epoch)
        .filter(|&e| acct.effective(e, history) > 0)
        .collect();
    let Some(d) = acct.delegation.as_ref() else {
        return Ok(ExitStatus {
            epochs: vec![],
            earning_now,
            withdrawable,
        });
    };
    if !mainnet {
        let epochs = counted
            .into_iter()
            .map(|e| (e, JitoEpoch::NotChecked))
            .collect();
        return Ok(ExitStatus {
            epochs,
            earning_now,
            withdrawable,
        });
    }
    let tdas: Vec<_> = counted
        .iter()
        .map(|&e| jito::tip_distribution_account(&d.voter, e))
        .collect();
    let tda_accounts = rpc.get_multiple_accounts(&tdas)?;
    let kobe = Kobe::new()?;
    let mut epochs = Vec::new();
    for (&e, tda) in counted.iter().zip(tda_accounts) {
        let root = jito::root_status(tda.as_ref().map(|a| a.data.as_slice()));
        let (mut leaves, indexed) = match root {
            Root::Uploaded => {
                let leaves: Vec<_> = kobe
                    .by_authority(&acct.staker, e)?
                    .into_iter()
                    .filter(|l| l.claimant == acct.pubkey)
                    .collect();
                let indexed = !leaves.is_empty() || kobe.has_validator(&d.voter, e)?;
                (leaves, indexed)
            }
            _ => (vec![], false),
        };
        jito::resolve(rpc, &mut leaves, epoch)?;
        epochs.push((e, classify(root, &leaves, indexed)));
    }
    Ok(ExitStatus {
        epochs,
        earning_now,
        withdrawable,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use jito::Leaf;
    use solana_sdk::pubkey::Pubkey;

    fn leaf(amount: u64, status: Status) -> Leaf {
        Leaf {
            claimant: Pubkey::new_unique(),
            epoch: 1103,
            amount,
            claim_status: Pubkey::new_unique(),
            status,
        }
    }

    #[test]
    fn root_not_uploaded_is_never_safe() {
        // Kobe has nothing yet, which must not be mistaken for "nothing owed".
        let j = classify(Root::NotUploaded, &[], false);
        assert_eq!(j, JitoEpoch::RootNotUploaded);
        assert!(!j.safe());
    }

    #[test]
    fn uploaded_but_not_indexed_waits() {
        assert!(!classify(Root::Uploaded, &[], false).safe());
        assert_eq!(classify(Root::Uploaded, &[], true), JitoEpoch::NoLeaf);
    }

    #[test]
    fn pending_blocks_and_claimed_or_below_floor_passes() {
        let pending = classify(Root::Uploaded, &[leaf(9_000_000, Status::Pending)], true);
        assert_eq!(pending, JitoEpoch::Pending(9_000_000));
        assert!(!pending.safe());
        let mixed = [
            leaf(9_000_000, Status::Claimed),
            leaf(4_000, Status::BelowFloor),
        ];
        assert_eq!(
            classify(Root::Uploaded, &mixed, true),
            JitoEpoch::Claimed(9_000_000)
        );
        assert!(classify(Root::Uploaded, &[leaf(4_000, Status::BelowFloor)], true).safe());
        assert!(classify(Root::NoTipAccount, &[], false).safe());
    }

    #[test]
    fn earning_this_epoch_is_not_safe() {
        let s = ExitStatus {
            epochs: vec![(1103, JitoEpoch::Claimed(1))],
            earning_now: true,
            withdrawable: false,
        };
        assert!(!s.safe());
    }
}
