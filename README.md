# stake-harvest

Restake the SOL that sits idle inside your native stake accounts.

Jito pays MEV rewards straight into your stake account, but as plain lamports. Unlike
inflation rewards, they are never added to your delegation, so they earn nothing until you
move them. Withdrawing them by hand and restaking them is several manual steps, and anything
under the 1 SOL minimum delegation can't be restaked on its own.

`stake-harvest` finds that idle SOL, pools it per validator, and restakes it in one
transaction, without touching your delegated principal. It can also report whether your
recent Jito MEV was actually claimed.

```
$ stake-harvest scan G9WnFE63RCS8tMxumc7M8eExYnvj2iehTEMLgV89EGg7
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
```

- `-u/--url`: an RPC URL or `m`/`d`/`t`/`l`. Defaults to `$RPC_URL`, then mainnet-beta.
- `-k/--keypair`: a keypair file, `usb://ledger`, or `prompt://`. Defaults to `~/.config/solana/id.json`.
- `--simulate-as <PUBKEY>`: dry-runs `harvest` or `merge` as any wallet, without its key.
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

## Safety

- **Dry run by default.** Every transaction is simulated against current state (at `confirmed`
  commitment) and only sent with `--send`.
- **Principal is untouched.** It withdraws at most `lamports − delegated − max(stored rent,
  current rent)`. The stake program enforces this anyway; the stricter of the two rent values
  means the tool never asks for more than the program allows.
- **Lockups are respected.** Accounts under an active lockup are skipped and listed.
- **Deactivating and inactive accounts are never harvested.**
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

- **Unit tests:** `cargo test` covers seed derivation, the withdrawable math, pooling,
  thresholds, batching, and merge discovery.
- **End to end on `solana-test-validator`:**
  - Pooled harvest from two accounts, each below the minimum.
  - Merge refused while the new account was activating (`MergeTransientStake`), then succeeded.
  - Rent returned to the wallet.
  - A second cycle that also picked up the leftover dust.
- **Mainnet simulations** (`--simulate-as`):
  - A 6,516 SOL harvest.
  - An 8-account pooled harvest.
  - A two-validator harvest.

## Limits

- Restaking needs at least the minimum delegation (1 SOL) plus rent per new account. Smaller
  amounts are reported; leave them to accumulate, or use `--withdraw-only`.
- The Jito MEV column depends on Kobe and is mainnet-only.
- `scan` uses `getProgramAccounts` with filters. The public mainnet RPC currently allows this;
  heavily rate-limited endpoints may not.
