# stake-harvest

Restake the SOL that sits idle inside your native stake accounts.

Jito pays MEV rewards straight into your stake account, but as plain lamports. Unlike
inflation rewards, they are never added to your delegation, so they earn nothing until you
move them. Withdrawing them by hand and restaking them is several manual steps, and anything
under the 1 SOL minimum delegation can't be restaked on its own.

`stake-harvest` finds that idle SOL, pools it per validator, and restakes it in one
transaction, without touching your delegated principal. It can also report whether your
recent Jito MEV was actually claimed.

Since v0.2 it can also:

- **Compound with only the stake key.** It restakes idle SOL every epoch, and the withdraw key
  never touches the machine running it.
- **Close an account without losing the last MEV payout.** `withdraw` waits until Jito has paid
  the final epoch before it empties the account.

```
$ stake-harvest scan <WALLET>
staking yield 5.37% APY (your last inflation reward)

ACCOUNT      VALIDATOR    STATE               DELEGATED          IDLE    LOST/YR  JITO MEV (10 ep)
3gJAb3XG…    86Sw9R6y…    active             5,720.0675        5.2543       0.28      0.3979  claimed
5JbzzCiW…    86Sw9R6y…    active             5,720.0675        5.2543       0.28      0.3979  claimed
Cs6a3nQu…    ErvMUdtM…    active             6,499.8020        4.1668       0.22      0.2945  claimed

3 accounts, 3 staking   delegated 17,939.9372 SOL   idle 14.6754 SOL   ≈ 0.79 SOL/yr not earned
```

## How much is idle

A scan of every delegated stake account on mainnet, taken at epoch 1104 (1.06M accounts on
673 validators):

- **1.35M SOL** sits undelegated inside accounts that are still staking.
- Some of that is parked on purpose: one account holds 186k idle against 21k staked.
- **610k SOL across ~419k accounts** is idle that is ≤2% of the account's own stake. That is
  the shape of accumulated MEV.
- In **2,834** wallet/validator pairs, no single account has enough idle to restake, but the
  accounts pooled together do (4,531 SOL).

## Install

```
cargo install --path .
```

## Use

```
stake-harvest scan [WALLET]             # read-only: idle SOL, yield lost, Jito MEV status
stake-harvest harvest                   # simulate the restake
stake-harvest harvest --send            # sign and send
stake-harvest merge --send              # next epoch: fold the new account back in

stake-harvest compound --send --watch   # stake key only: restake idle SOL every epoch
stake-harvest unstake <ACCOUNT> --send  # deactivate
stake-harvest withdraw <ACCOUNT> --wait --send   # close it once Jito has paid out
```

- `-u/--url`: an RPC URL or `m`/`d`/`t`/`l`. Defaults to `$RPC_URL`, then mainnet-beta.
- `-k/--keypair`: a keypair file, `usb://ledger`, or `prompt://`. Defaults to `~/.config/solana/id.json`.
- `--simulate-as <PUBKEY>`: dry-runs any command as any wallet, without its key.
- `--fee-payer <SIGNER>`: pays fees instead of the signer, for a cold key that holds no SOL. With
  `--simulate-as`, a pubkey is enough.
- `--withdraw-only`: sends idle SOL to the wallet instead of restaking it.
- `--staker <SIGNER>`: needed when the stake authority differs from the withdraw authority.
- `--priority-fee <µlamports/CU>`
- `--account <PUBKEY>`: limits the harvest to the given accounts.

## What it does on-chain

**harvest:** one transaction per validator (and per set of authorities), signed by the withdraw
authority:

1. `Withdraw` the idle lamports from up to 10 stake accounts. Idle means
   `lamports − delegated − rent reserve`. The stake program lets you withdraw that amount
   from an active account; the delegation is never touched.
2. `CreateAccountWithSeed` a new stake account with the same staker and withdrawer, funded by
   those lamports.
3. `DelegateStake` it to the same validator.

The new account's address is derived from your withdraw authority with the seed
`hv<epoch>.<n>-<target>`, where `<target>` is the account it will later merge into.

**merge:** once the new account is fully active (the next epoch), the tool `Merge`s it into its
target. In the same transaction it withdraws the rent reserve freed by the merge back to your
wallet. `merge` only touches accounts whose address matches that seed scheme, so it cannot
merge accounts it didn't create.

**compound:** signed by the stake authority alone, using `MoveLamports` and `MoveStake`
(SIMD-0148):

1. Epoch N: `MoveLamports` the idle SOL into a helper stake account and `DelegateStake` it to
   the same validator. The helper is created the first time, at an address derived from the
   stake authority with the seed `cp-<account>`. It gets the same authorities and lockup as
   the main account.
2. Epoch N+1, once the helper is active: `MoveStake` it back into the main account, then repeat
   step 1 with the new idle SOL, all in one transaction.

The main account's delegation grows every epoch. The helper is reused, so new accounts don't
pile up. With
`--watch` it runs once per epoch, `--settle-minutes` (default 150) after the epoch starts, so
that inflation rewards and the Jito claim have already landed.

**withdraw:** a single `Withdraw` of the whole balance, sent only after the payout check below
passes.

## Compound with only the stake key

The withdraw authority is the key that can take your SOL, so it belongs offline. The stake
authority can delegate, deactivate and move stake between accounts with the same authorities,
but it can't withdraw. `compound` needs only that key, so you can run it on a server:

```
$ stake-harvest -k staker.json compound
stake-harvest compound   stake authority <STAKER>   epoch 1104   dry run

4uEX6TQg… on CcaHc2L4…
    create helper BPpguEh4… (seed cp-4uEX6TQg…)
    restake         6,516.1294 SOL  account → helper, delegated to the same validator
    simulation ok (35207 CU, 695 bytes)

would restake 6,516.1294 SOL and move back 0.0000 SOL in 1 transaction(s); no withdraw key used
```

That is a mainnet dry run (`--simulate-as`) of a real wallet holding 6,516 idle SOL.

- If the stake key leaks, an attacker can deactivate or redelegate your stake, but can't
  withdraw it.
- It works for accounts under lockup, because the helper copies the lockup.
- The stake authority pays the fees and, once per account, the helper's rent. That rent stays
  in the helper, which your withdraw authority controls.
- Below the 1 SOL minimum delegation, idle SOL is left to accumulate until there is enough.

## Closing a stake account safely

Jito pays an epoch's MEV during the next epoch, by claiming it into the stake account.
Deactivated stake becomes withdrawable at the start of that same next epoch. Withdraw
everything as soon as you can, and you close the account before Jito pays the last epoch, so
that payout is at risk.

`withdraw` checks every recent epoch in which the stake counted. It reads the epoch's tip
distribution account on-chain, then the account's leaf in Kobe, then the leaf's `ClaimStatus`.
It closes the account only when each epoch has been paid or provably owes nothing:

```
$ stake-harvest withdraw <ACCOUNT>
stake-harvest withdraw <ACCOUNT>   epoch 1104   inactive   balance 1.8423 SOL
    epoch 1101  ok    no MEV owed to this account
    epoch 1102  ok    no MEV owed to this account
    epoch 1103  ok    claimed 0.0107 SOL

close: withdraw all 1.8423 SOL to <WALLET>
```

Until then it waits, and says why:

```
    epoch 1104  WAIT  stake still counts this epoch; its MEV is paid during epoch 1105
```

Other reasons to wait: the epoch's merkle root isn't uploaded yet, Kobe hasn't indexed it, or a
leaf isn't claimed yet. A validator without a Jito tip account, or a leaf under the 5,000-lamport
claim floor, owes nothing. `--wait` re-checks every 10 minutes and closes the account once it is
safe. `--force` skips the check.

## Safety

- **Dry run by default.** Every transaction is simulated against current state (at `confirmed`
  commitment) and only sent with `--send`.
- **Principal is untouched.** It withdraws at most `lamports − delegated − max(stored rent,
  current rent)`. The stake program enforces this anyway; the stricter of the two rent values
  means the tool never asks for more than the program allows.
- **Lockups are respected.** Accounts under an active lockup are skipped and listed.
- **Deactivating and inactive accounts are never harvested.**
- **Least privilege.** `compound` and `unstake` need only the stake authority. Every command
  checks the account's authorities before it builds a transaction.
- **Stake program errors are named.** A failed simulation reports the `StakeError` name and the
  likely cause, for example `EpochRewardsActive` in the first minutes of an epoch.
- **No program, no custody.** It uses only the native stake and system programs, and your key
  signs everything.

## Jito MEV status

`scan` asks Jito's Kobe API which MEV leaves were owed to your stake accounts over the last 10
epochs. It then checks on-chain for each leaf's `ClaimStatus` account:

- **claimed**: the payout landed.
- **claim pending**: the previous epoch's tree is still being claimed. Don't close the account
  yet.
- **below floor**: Jito's claim bot skips leaves under 5,000 lamports.
- **unclaimed**: owed, but never claimed.

## Tested

- **Unit tests:** `cargo test` (20 tests) covers:
  - seed derivation, the withdrawable math, pooling, thresholds, batching and merge discovery;
  - compound planning: a new helper; moving back and restaking in one transaction; below the
    minimum; an activating helper; authority checks; the copied lockup;
  - the withdraw payout check.
- **End to end on `solana-test-validator`:**
  - Pooled harvest from two accounts, each below the minimum.
  - Merge refused while the new account was activating (`MergeMismatch`), then succeeded.
  - Rent returned to the wallet.
  - A second cycle that also picked up the leftover dust.
  - Compound over three epochs with only the stake key:
    - created the helper and restaked;
    - moved it back while below the minimum and accumulated;
    - reused the helper.
  - `--watch` ran on its own, then `unstake`.
  - `withdraw` refused the wrong key, waited through cooldown, and closed the account with an
    unfunded withdraw key and `--fee-payer`.
- **Mainnet simulations** (`--simulate-as`):
  - A 6,516 SOL harvest.
  - An 8-account pooled harvest.
  - A two-validator harvest.
  - A 6,516 SOL compound with only the stake key.
  - The `withdraw` check against real Jito data: two closable accounts, and one still cooling
    down.

## Limits

- Restaking needs at least the minimum delegation (1 SOL) plus rent per new account. Smaller
  amounts are reported; leave them to accumulate, or use `--withdraw-only`.
- `compound` needs the stake account to be fully active, and the stake authority to hold a
  little SOL for fees.
- `compound --watch` and `withdraw --wait` are plain loops. Run them under `tmux`, systemd or
  cron.
- The Jito MEV column and the `withdraw` check depend on Kobe and are mainnet-only. On other
  clusters, `withdraw` checks only the cooldown.
- `scan` uses `getProgramAccounts` with filters. The public mainnet RPC currently allows this;
  heavily rate-limited endpoints may not.
