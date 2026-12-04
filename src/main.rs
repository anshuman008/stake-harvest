mod chain;
mod compound;
mod exit;
mod harvest;
mod jito;

use anyhow::{Context, Result, anyhow};
use chain::{StakeAcct, short, sol};
use clap::{CommandFactory, FromArgMatches, Parser, Subcommand};
#[allow(deprecated)] // stable in 3.1; 4.x gates it behind `agave-unstable-api`
use solana_clap_v3_utils::keypair::signer_from_path;
use solana_commitment_config::CommitmentConfig;
use solana_rpc_client::rpc_client::RpcClient;
use solana_rpc_client_api::config::RpcSimulateTransactionConfig;
use solana_sdk::{
    instruction::Instruction,
    message::Message,
    pubkey::Pubkey,
    signer::{Signer, null_signer::NullSigner},
    transaction::Transaction,
};
use std::collections::{BTreeMap, BTreeSet};
use std::str::FromStr;

const MAINNET_GENESIS: &str = "5eykt4UsFv8P8NJdTREpY1vzqKqZKvdpKuc147dw2N9d";
const PACKET_DATA_SIZE: u64 = 1232;

#[derive(Parser)]
#[clap(
    name = "stake-harvest",
    version,
    about = "Find SOL sitting idle in native stake accounts (Jito MEV lands there undelegated) and restake it"
)]
struct Cli {
    /// RPC URL or moniker: m[ainnet-beta], d[evnet], t[estnet], l[ocalhost]. Defaults to $RPC_URL, then mainnet-beta.
    #[clap(short = 'u', long, global = true)]
    url: Option<String>,
    /// Signer: keypair file, usb://ledger, prompt://. Defaults to ~/.config/solana/id.json.
    #[clap(short = 'k', long, global = true)]
    keypair: Option<String>,
    /// Pays transaction fees instead of the signer, e.g. when a cold withdraw key holds no SOL.
    /// With --simulate-as, a pubkey is enough.
    #[clap(long, global = true)]
    fee_payer: Option<String>,
    #[clap(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Show idle SOL and recent Jito MEV for every stake account a wallet controls (read-only)
    Scan {
        /// Wallet (stake or withdraw authority). Defaults to the signer's pubkey.
        wallet: Option<String>,
        /// Jito MEV epochs to check
        #[clap(long, default_value_t = 10)]
        jito_epochs: u64,
        /// Skip the Jito MEV check
        #[clap(long)]
        no_jito: bool,
        /// List every account instead of the top 20
        #[clap(long)]
        all: bool,
    },
    /// Restake idle SOL: withdraw it and delegate it to the same validator in one transaction.
    /// Simulates only, unless --send.
    Harvest {
        /// Sign and send. Without it, every transaction is only simulated.
        #[clap(long)]
        send: bool,
        /// Only withdraw idle SOL to the wallet; don't restake
        #[clap(long)]
        withdraw_only: bool,
        /// Limit to these stake accounts (repeatable)
        #[clap(long = "account")]
        accounts: Vec<String>,
        /// Stake authority signer, if it differs from the withdraw authority
        #[clap(long)]
        staker: Option<String>,
        /// Priority fee in micro-lamports per compute unit
        #[clap(long, default_value_t = 0)]
        priority_fee: u64,
        /// Dry-run as this withdraw authority without its key (simulation only)
        #[clap(long, conflicts_with = "send")]
        simulate_as: Option<String>,
    },
    /// Merge activated harvest accounts back into the original stake account.
    /// Simulates only, unless --send.
    Merge {
        #[clap(long)]
        send: bool,
        #[clap(long)]
        staker: Option<String>,
        #[clap(long, default_value_t = 0)]
        priority_fee: u64,
        /// Dry-run as this withdraw authority without its key (simulation only)
        #[clap(long, conflicts_with = "send")]
        simulate_as: Option<String>,
    },
    /// Compound idle SOL using only the stake authority: MoveLamports into a helper account,
    /// delegate it, MoveStake it back next epoch. The withdraw key is never needed.
    /// Simulates only, unless --send.
    Compound {
        #[clap(long)]
        send: bool,
        /// Keep running: compound once per epoch, after rewards and Jito claims land
        #[clap(long)]
        watch: bool,
        /// With --watch: minutes to wait after each epoch starts (Jito claims take ~2h)
        #[clap(long, default_value_t = 150)]
        settle_minutes: u64,
        /// With --watch: seconds between epoch checks
        #[clap(long, default_value_t = 300, hide = true)]
        poll_secs: u64,
        /// Limit to these stake accounts (repeatable)
        #[clap(long = "account")]
        accounts: Vec<String>,
        #[clap(long, default_value_t = 0)]
        priority_fee: u64,
        /// Dry-run as this stake authority without its key (simulation only)
        #[clap(long, conflicts_with = "send")]
        simulate_as: Option<String>,
    },
    /// Deactivate stake accounts (stake authority). Simulates only, unless --send.
    Unstake {
        #[clap(required = true)]
        accounts: Vec<String>,
        #[clap(long)]
        send: bool,
        #[clap(long, default_value_t = 0)]
        priority_fee: u64,
        /// Dry-run as this stake authority without its key (simulation only)
        #[clap(long, conflicts_with = "send")]
        simulate_as: Option<String>,
    },
    /// Close a deactivated stake account, but only after Jito has paid its last MEV.
    /// Simulates only, unless --send.
    Withdraw {
        account: String,
        /// Destination (defaults to the withdraw authority)
        #[clap(long)]
        to: Option<String>,
        #[clap(long)]
        send: bool,
        /// Keep checking until it is safe, then withdraw
        #[clap(long)]
        wait: bool,
        /// Skip the Jito payout check
        #[clap(long)]
        force: bool,
        /// With --wait: seconds between checks
        #[clap(long, default_value_t = 600, hide = true)]
        poll_secs: u64,
        #[clap(long, default_value_t = 0)]
        priority_fee: u64,
        /// Dry-run as this withdraw authority without its key (simulation only)
        #[clap(long, conflicts_with = "send")]
        simulate_as: Option<String>,
    },
}

impl Cmd {
    fn simulate_as(&self) -> Option<&String> {
        match self {
            Cmd::Scan { .. } => None,
            Cmd::Harvest { simulate_as, .. }
            | Cmd::Merge { simulate_as, .. }
            | Cmd::Compound { simulate_as, .. }
            | Cmd::Unstake { simulate_as, .. }
            | Cmd::Withdraw { simulate_as, .. } => simulate_as.as_ref(),
        }
    }
}

fn resolve_url(url: Option<String>) -> String {
    let url = url
        .or_else(|| std::env::var("RPC_URL").ok())
        .unwrap_or_else(|| "m".into());
    match url.as_str() {
        "m" | "mainnet-beta" => "https://api.mainnet-beta.solana.com".into(),
        "d" | "devnet" => "https://api.devnet.solana.com".into(),
        "t" | "testnet" => "https://api.testnet.solana.com".into(),
        "l" | "localhost" => "http://127.0.0.1:8899".into(),
        _ => url,
    }
}

#[allow(deprecated)]
fn main() -> Result<()> {
    let matches = Cli::command().get_matches();
    let cli = Cli::from_arg_matches(&matches)?;
    let rpc =
        RpcClient::new_with_commitment(resolve_url(cli.url.clone()), CommitmentConfig::confirmed());
    let keypair_path = cli.keypair.clone().unwrap_or_else(|| {
        format!(
            "{}/.config/solana/id.json",
            std::env::var("HOME").unwrap_or_default()
        )
    });
    let mut wallet_manager = None;
    let mut load_signer = |path: &str, name: &str| -> Result<Box<dyn Signer>> {
        signer_from_path(&matches, path, name, &mut wallet_manager)
            .map_err(|e| anyhow!("{name}: {e}"))
    };
    let fee_payer: Option<Box<dyn Signer>> = match &cli.fee_payer {
        None => None,
        Some(p) => Some(match Pubkey::from_str(p) {
            Ok(pk) if cli.cmd.simulate_as().is_some() => Box::new(NullSigner::new(&pk)),
            _ => load_signer(p, "fee-payer")?,
        }),
    };

    match cli.cmd {
        Cmd::Scan {
            wallet,
            jito_epochs,
            no_jito,
            all,
        } => {
            let wallet = match wallet {
                Some(w) => Pubkey::from_str(&w).context("wallet must be a base58 pubkey")?,
                None => load_signer(&keypair_path, "keypair")?.pubkey(),
            };
            scan(&rpc, &wallet, if no_jito { 0 } else { jito_epochs }, all)
        }
        Cmd::Harvest {
            send,
            withdraw_only,
            accounts,
            staker,
            priority_fee,
            simulate_as,
        } => {
            let signer = match simulate_as {
                Some(pk) => Box::new(NullSigner::new(&Pubkey::from_str(&pk)?)) as Box<dyn Signer>,
                None => load_signer(&keypair_path, "keypair")?,
            };
            let staker = staker.map(|s| load_signer(&s, "staker")).transpose()?;
            let only = accounts
                .iter()
                .map(|a| Pubkey::from_str(a))
                .collect::<Result<Vec<_>, _>>()?;
            run_harvest(
                &rpc,
                signer.as_ref(),
                fee_payer.as_deref().unwrap_or(signer.as_ref()),
                staker.as_deref(),
                send,
                withdraw_only,
                &only,
                priority_fee,
            )
        }
        Cmd::Merge {
            send,
            staker,
            priority_fee,
            simulate_as,
        } => {
            let signer = match simulate_as {
                Some(pk) => Box::new(NullSigner::new(&Pubkey::from_str(&pk)?)) as Box<dyn Signer>,
                None => load_signer(&keypair_path, "keypair")?,
            };
            let staker = staker.map(|s| load_signer(&s, "staker")).transpose()?;
            run_merge(
                &rpc,
                signer.as_ref(),
                fee_payer.as_deref().unwrap_or(signer.as_ref()),
                staker.as_deref(),
                send,
                priority_fee,
            )
        }
        Cmd::Compound {
            send,
            watch,
            settle_minutes,
            poll_secs,
            accounts,
            priority_fee,
            simulate_as,
        } => {
            let signer = match simulate_as {
                Some(pk) => Box::new(NullSigner::new(&Pubkey::from_str(&pk)?)) as Box<dyn Signer>,
                None => load_signer(&keypair_path, "keypair")?,
            };
            let only = parse_pubkeys(&accounts)?;
            loop {
                let epoch = run_compound(
                    &rpc,
                    signer.as_ref(),
                    fee_payer.as_deref().unwrap_or(signer.as_ref()),
                    &only,
                    send,
                    priority_fee,
                )?;
                if !watch {
                    return Ok(());
                }
                wait_for_next_epoch(&rpc, epoch, poll_secs, settle_minutes)?;
            }
        }
        Cmd::Unstake {
            accounts,
            send,
            priority_fee,
            simulate_as,
        } => {
            let signer = match simulate_as {
                Some(pk) => Box::new(NullSigner::new(&Pubkey::from_str(&pk)?)) as Box<dyn Signer>,
                None => load_signer(&keypair_path, "keypair")?,
            };
            run_unstake(
                &rpc,
                signer.as_ref(),
                fee_payer.as_deref().unwrap_or(signer.as_ref()),
                &parse_pubkeys(&accounts)?,
                send,
                priority_fee,
            )
        }
        Cmd::Withdraw {
            account,
            to,
            send,
            wait,
            force,
            poll_secs,
            priority_fee,
            simulate_as,
        } => {
            let signer = match simulate_as {
                Some(pk) => Box::new(NullSigner::new(&Pubkey::from_str(&pk)?)) as Box<dyn Signer>,
                None => load_signer(&keypair_path, "keypair")?,
            };
            let to = to.map(|t| Pubkey::from_str(&t)).transpose()?;
            run_withdraw(
                &rpc,
                signer.as_ref(),
                fee_payer.as_deref().unwrap_or(signer.as_ref()),
                &Pubkey::from_str(&account)?,
                to,
                WithdrawOpts {
                    send,
                    wait,
                    force,
                    poll_secs,
                    priority_fee,
                },
            )
        }
    }
}

fn parse_pubkeys(v: &[String]) -> Result<Vec<Pubkey>> {
    v.iter()
        .map(|a| Pubkey::from_str(a).with_context(|| format!("{a} is not a pubkey")))
        .collect()
}

fn is_mainnet(rpc: &RpcClient) -> Result<bool> {
    Ok(rpc.get_genesis_hash()?.to_string() == MAINNET_GENESIS)
}

fn scan(rpc: &RpcClient, wallet: &Pubkey, jito_epochs: u64, all: bool) -> Result<()> {
    let epoch = rpc.get_epoch_info()?.epoch;
    let mut accts = chain::stake_accounts(rpc, wallet)?;
    println!("stake-harvest scan {}   epoch {epoch}", wallet);
    if accts.is_empty() {
        println!("no stake accounts with this wallet as stake or withdraw authority");
        return Ok(());
    }
    let y = chain::staking_yield(rpc, &accts, epoch);
    println!("staking yield {:.2}% APY ({})\n", y.apy * 100.0, y.source);

    let mainnet = rpc.get_genesis_hash()?.to_string() == MAINNET_GENESIS;
    let leaves = if jito_epochs > 0 && mainnet {
        let authorities: BTreeSet<Pubkey> = accts.iter().map(|a| a.staker).collect();
        if authorities.len() > 5 {
            eprintln!(
                "note: {} distinct stake authorities; checking Jito MEV for the first 5",
                authorities.len()
            );
        }
        let authorities = authorities.into_iter().take(5).collect();
        match jito::leaves(rpc, &authorities, epoch, jito_epochs) {
            Ok(l) => Some(l),
            Err(e) => {
                eprintln!("note: Jito MEV check skipped: {e:#}");
                None
            }
        }
    } else {
        None
    };
    let mut by_account: BTreeMap<Pubkey, Vec<&jito::Leaf>> = BTreeMap::new();
    for l in leaves.iter().flatten() {
        by_account.entry(l.claimant).or_default().push(l);
    }

    accts.sort_by_key(|a| {
        (
            !a.is_staking(),
            std::cmp::Reverse(a.idle()),
            std::cmp::Reverse(a.lamports),
        )
    });
    let jito_hdr = if leaves.is_some() {
        format!("JITO MEV ({jito_epochs} ep)")
    } else {
        String::new()
    };
    println!(
        "{:<11}  {:<11}  {:<12}  {:>15}  {:>12}  {:>9}  {}",
        "ACCOUNT", "VALIDATOR", "STATE", "DELEGATED", "IDLE", "LOST/YR", jito_hdr
    );
    // Accounts that are no longer staking are summarised, not listed, unless --all.
    let listed: Vec<&StakeAcct> = accts.iter().filter(|a| all || a.is_staking()).collect();
    let shown = if all {
        listed.len()
    } else {
        listed.len().min(20)
    };
    for a in &listed[..shown] {
        let voter = a
            .delegation
            .as_ref()
            .map_or("-".into(), |d| short(&d.voter));
        let (delegated, idle, lost) = if a.is_staking() {
            (
                sol(a.delegated()),
                sol(a.idle()),
                format!("{:.2}", a.idle() as f64 / 1e9 * y.apy),
            )
        } else {
            (sol(a.lamports), "-".into(), "-".into())
        };
        let mut state = a.state(epoch).to_string();
        if a.locked(epoch) {
            state.push('*');
        }
        let jito_col = by_account
            .get(&a.pubkey)
            .map(|ls| jito_cell(ls))
            .unwrap_or_default();
        println!(
            "{:<11}  {:<11}  {:<12}  {:>15}  {:>12}  {:>9}  {}",
            short(&a.pubkey),
            voter,
            state,
            delegated,
            idle,
            lost,
            jito_col
        );
    }
    if shown < listed.len() {
        println!("… {} more staking accounts (--all)", listed.len() - shown);
    }
    let resting: Vec<&StakeAcct> = accts.iter().filter(|a| !a.is_staking()).collect();
    if !all && !resting.is_empty() {
        let held: u64 = resting.iter().map(|a| a.lamports).sum();
        println!(
            "+ {} not staking (deactivating/inactive/undelegated) holding {} SOL (--all to list)",
            resting.len(),
            sol(held)
        );
    }

    let staking: Vec<&StakeAcct> = accts.iter().filter(|a| a.is_staking()).collect();
    let idle: u64 = staking.iter().map(|a| a.idle()).sum();
    let delegated: u64 = staking.iter().map(|a| a.delegated()).sum();
    println!(
        "\n{} accounts, {} staking   delegated {} SOL   idle {} SOL   ≈ {:.2} SOL/yr not earned",
        accts.len(),
        staking.len(),
        sol(delegated),
        sol(idle),
        idle as f64 / 1e9 * y.apy
    );
    if accts.iter().any(|a| a.locked(epoch)) {
        println!("* under lockup: withdrawing needs the custodian's signature");
    }
    if idle > 0 && staking.iter().any(|a| a.withdrawer == *wallet) {
        println!("restake it: stake-harvest harvest   (simulates first; --send to execute)");
    }
    if let Some(leaves) = &leaves {
        jito_summary(leaves, epoch, jito_epochs);
    }
    Ok(())
}

fn jito_cell(leaves: &[&jito::Leaf]) -> String {
    use jito::Status::*;
    let total: u64 = leaves.iter().map(|l| l.amount).sum();
    let flag = if leaves.iter().any(|l| l.status == Unclaimed) {
        "unclaimed!"
    } else if leaves.iter().any(|l| l.status == Pending) {
        "claim pending"
    } else if leaves.iter().all(|l| l.status == BelowFloor) {
        "below floor"
    } else {
        "claimed"
    };
    format!("{:>10}  {flag}", sol(total))
}

fn jito_summary(leaves: &[jito::Leaf], epoch: u64, epochs: u64) {
    use jito::Status::*;
    let sum = |s: jito::Status| -> (usize, u64) {
        let v: Vec<_> = leaves.iter().filter(|l| l.status == s).collect();
        (v.len(), v.iter().map(|l| l.amount).sum())
    };
    let (nc, c) = sum(Claimed);
    let (np, p) = sum(Pending);
    let (nb, b) = sum(BelowFloor);
    let (nu, u) = sum(Unclaimed);
    println!(
        "\nJito MEV owed to these accounts, tree epochs {}..={}:",
        epoch.saturating_sub(epochs),
        epoch - 1
    );
    println!("  claimed      {nc:>5} leaves  {:>14} SOL", sol(c));
    if np > 0 {
        println!(
            "  pending      {np:>5} leaves  {:>14} SOL   ← epoch {} still being claimed: don't close these accounts yet",
            sol(p),
            epoch - 1
        );
    }
    if nb > 0 {
        println!(
            "  below floor  {nb:>5} leaves  {:>14} SOL   (Jito skips leaves under {} lamports)",
            sol(b),
            jito::CLAIM_FLOOR
        );
    }
    if nu > 0 {
        println!(
            "  unclaimed    {nu:>5} leaves  {:>14} SOL   ← owed but never claimed",
            sol(u)
        );
    }
}

/// Simulate every transaction; with `send`, sign and send the ones that simulate cleanly.
fn execute(
    rpc: &RpcClient,
    payer: &dyn Signer,
    signers: &[&dyn Signer],
    mut ixs: Vec<Instruction>,
    priority_fee: u64,
    send: bool,
) -> Result<bool> {
    if priority_fee > 0 {
        ixs.insert(
            0,
            solana_compute_budget_interface::ComputeBudgetInstruction::set_compute_unit_price(
                priority_fee,
            ),
        );
    }
    let message = Message::new(&ixs, Some(&payer.pubkey()));
    let mut tx = Transaction::new_unsigned(message);
    let sim = rpc.simulate_transaction_with_config(
        &tx,
        RpcSimulateTransactionConfig {
            sig_verify: false,
            replace_recent_blockhash: true,
            // Default is finalized, which lags ~13s: a Jito claim that just landed would make
            // the withdraw look larger than the balance.
            commitment: Some(rpc.commitment()),
            ..Default::default()
        },
    )?;
    if let Some(err) = sim.value.err {
        println!("    simulation FAILED: {err}");
        if let Some(hint) = stake_error_hint(&err.to_string(), &tx) {
            println!("    → {hint}");
        }
        if err.to_string().contains("no record of a prior credit") {
            println!(
                "    → fee payer {} holds no SOL: fund it, or pass --fee-payer <SIGNER>",
                payer.pubkey()
            );
        }
        for line in sim
            .value
            .logs
            .unwrap_or_default()
            .iter()
            .rev()
            .take(4)
            .rev()
        {
            println!("      {line}");
        }
        return Ok(false);
    }
    let size = bincode::serialized_size(&tx).unwrap_or(0);
    if size > PACKET_DATA_SIZE {
        println!(
            "    transaction is {size} bytes, over the {PACKET_DATA_SIZE}-byte limit; use --account to split"
        );
        return Ok(false);
    }
    println!(
        "    simulation ok ({} CU, {size} bytes)",
        sim.value.units_consumed.unwrap_or(0)
    );
    if !send {
        return Ok(true);
    }
    let required: BTreeSet<Pubkey> = tx.message.account_keys
        [..tx.message.header.num_required_signatures as usize]
        .iter()
        .copied()
        .collect();
    let mut use_signers: Vec<&dyn Signer> = Vec::new();
    for s in signers.iter().chain(std::iter::once(&payer)) {
        if required.contains(&s.pubkey()) && !use_signers.iter().any(|u| u.pubkey() == s.pubkey()) {
            use_signers.push(*s);
        }
    }
    let blockhash = rpc.get_latest_blockhash()?;
    tx.try_sign(&use_signers, blockhash).context("signing")?;
    let sig = rpc.send_and_confirm_transaction_with_spinner(&tx)?;
    println!("    sent: {sig}");
    Ok(true)
}

#[allow(clippy::too_many_arguments)]
fn run_harvest(
    rpc: &RpcClient,
    signer: &dyn Signer,
    payer: &dyn Signer,
    staker: Option<&dyn Signer>,
    send: bool,
    withdraw_only: bool,
    only: &[Pubkey],
    priority_fee: u64,
) -> Result<()> {
    let withdrawer = signer.pubkey();
    let epoch = rpc.get_epoch_info()?.epoch;
    let accts = chain::stake_accounts(rpc, &withdrawer)?;
    let params = harvest::HarvestParams {
        withdrawer,
        staker_signer: staker.map(|s| s.pubkey()),
        epoch,
        rent: rpc.get_minimum_balance_for_rent_exemption(chain::STAKE_ACCOUNT_SIZE as usize)?,
        min_delegation: rpc.get_stake_minimum_delegation()?,
        withdraw_only,
        only,
    };
    let (planned, skipped) = harvest::plan_harvest(&accts, &params);
    println!(
        "stake-harvest harvest   withdraw authority {withdrawer}   epoch {epoch}   {}",
        if send { "SENDING" } else { "dry run" }
    );

    let new_keys: Vec<Pubkey> = planned
        .iter()
        .filter_map(|p| p.new_account.as_ref().map(|(k, _)| *k))
        .collect();
    let mut taken = BTreeSet::new();
    for chunk in new_keys.chunks(100) {
        for (k, a) in chunk.iter().zip(rpc.get_multiple_accounts(chunk)?) {
            if a.is_some() {
                taken.insert(*k);
            }
        }
    }

    let mut signers: Vec<&dyn Signer> = vec![signer];
    signers.extend(staker);
    let (mut ok, mut moved) = (0usize, 0u64);
    for p in &planned {
        println!(
            "\nvalidator {}: {} SOL from {} account(s)",
            p.voter,
            sol(p.lamports),
            p.sources.len()
        );
        for (src, l) in &p.sources {
            println!("    withdraw {:>14} SOL  from {src}", sol(*l));
        }
        match &p.new_account {
            Some((k, seed)) => {
                if taken.contains(k) {
                    println!(
                        "    skip: {k} already exists (harvested this epoch); run again next epoch"
                    );
                    continue;
                }
                println!(
                    "    create  {k} (seed {seed}) and delegate {} SOL to {}",
                    sol(p.lamports),
                    p.voter
                );
            }
            None => println!("    → to wallet {withdrawer} (withdraw only)"),
        }
        if execute(
            rpc,
            payer,
            &signers,
            p.instructions.clone(),
            priority_fee,
            send,
        )? {
            ok += 1;
            moved += p.lamports;
        }
    }
    for s in &skipped {
        println!(
            "\nvalidator {}: {} SOL skipped: {}",
            s.voter,
            sol(s.lamports),
            s.reason
        );
    }
    if planned.is_empty() && skipped.is_empty() {
        println!(
            "\nnothing to harvest: no idle SOL in stake accounts this wallet can withdraw from"
        );
        return Ok(());
    }
    let verb = if send { "harvested" } else { "would harvest" };
    println!("\n{verb} {} SOL in {ok} transaction(s)", sol(moved));
    if !send && ok > 0 {
        println!("run again with --send to execute");
    }
    if send && ok > 0 && !withdraw_only {
        println!("next epoch, once the new accounts are active: stake-harvest merge --send");
    }
    Ok(())
}

fn run_merge(
    rpc: &RpcClient,
    signer: &dyn Signer,
    payer: &dyn Signer,
    staker: Option<&dyn Signer>,
    send: bool,
    priority_fee: u64,
) -> Result<()> {
    let withdrawer = signer.pubkey();
    let epoch = rpc.get_epoch_info()?.epoch;
    let accts = chain::stake_accounts(rpc, &withdrawer)?;
    let merges = harvest::plan_merge(&accts, &withdrawer);
    println!(
        "stake-harvest merge   withdraw authority {withdrawer}   epoch {epoch}   {}",
        if send { "SENDING" } else { "dry run" }
    );
    if merges.is_empty() {
        println!("\nno harvest accounts to merge");
        return Ok(());
    }
    let mut signers: Vec<&dyn Signer> = vec![signer];
    signers.extend(staker);
    let mut ok = 0;
    for m in &merges {
        println!(
            "\nvalidator {}: merge {} ({} SOL) into {}",
            m.voter,
            m.source,
            sol(m.lamports),
            m.destination
        );
        if m.rent_returned > 0 {
            println!(
                "    return {} SOL rent reserve to {withdrawer}",
                sol(m.rent_returned)
            );
        }
        if !signers.iter().any(|s| s.pubkey() == m.staker) {
            println!(
                "    skip: stake authority {} must sign; pass --staker",
                m.staker
            );
            continue;
        }
        if execute(
            rpc,
            payer,
            &signers,
            m.instructions.clone(),
            priority_fee,
            send,
        )? {
            ok += 1;
        } else {
            println!(
                "    (a harvest account can only merge once fully active: the epoch after it was created)"
            );
        }
    }
    if !send && ok > 0 {
        println!("\nrun again with --send to execute");
    }
    if ok == 0 {
        println!("\nnothing ready to merge yet");
    }
    Ok(())
}

/// StakeError variants, in declaration order (solana-stake-interface).
const STAKE_ERRORS: [(&str, &str); 17] = [
    ("NoCreditsToRedeem", ""),
    (
        "LockupInForce",
        "the account is under lockup; the custodian must sign",
    ),
    ("AlreadyDeactivated", ""),
    ("TooSoonToRedelegate", ""),
    ("InsufficientStake", ""),
    (
        "MergeTransientStake",
        "an account is partly activated or deactivating",
    ),
    (
        "MergeMismatch",
        "accounts can't be combined yet: one is still activating or deactivating",
    ),
    ("CustodianMissing", ""),
    ("CustodianSignatureMissing", ""),
    ("InsufficientReferenceVotes", ""),
    (
        "VoteAddressMismatch",
        "the accounts are delegated to different validators",
    ),
    ("MinimumDelinquentEpochsForDeactivationNotMet", ""),
    ("InsufficientDelegation", "below the minimum delegation"),
    ("RedelegateTransientOrInactiveStake", ""),
    ("RedelegateToSameVoteAccount", ""),
    (
        "RedelegatedStakeMustFullyActivateBeforeDeactivationIsPermitted",
        "",
    ),
    (
        "EpochRewardsActive",
        "rewards are being paid at the start of the epoch; retry in a few minutes",
    ),
];

/// "Error processing Instruction N: custom program error: 0xX" from the stake program → name.
fn stake_error_hint(err: &str, tx: &Transaction) -> Option<String> {
    let rest = err.split("Instruction ").nth(1)?;
    let (idx, rest) = rest.split_once(':')?;
    let code = rest.split("custom program error: 0x").nth(1)?;
    let code = u32::from_str_radix(code.trim(), 16).ok()? as usize;
    let ix = tx
        .message
        .instructions
        .get(idx.trim().parse::<usize>().ok()?)?;
    let program = tx.message.account_keys.get(ix.program_id_index as usize)?;
    if *program != solana_stake_interface::program::ID {
        return None;
    }
    let (name, why) = STAKE_ERRORS.get(code)?;
    Some(if why.is_empty() {
        format!("StakeError::{name}")
    } else {
        format!("StakeError::{name}: {why}")
    })
}

fn wait_for_next_epoch(
    rpc: &RpcClient,
    epoch: u64,
    poll_secs: u64,
    settle_minutes: u64,
) -> Result<()> {
    println!(
        "\nwatching: next run after epoch {} starts + {settle_minutes} min",
        epoch + 1
    );
    loop {
        std::thread::sleep(std::time::Duration::from_secs(poll_secs.max(1)));
        match rpc.get_epoch_info() {
            Ok(info) if info.epoch > epoch => break,
            Ok(_) => {}
            Err(e) => eprintln!("rpc error while waiting (will retry): {e}"),
        }
    }
    std::thread::sleep(std::time::Duration::from_secs(settle_minutes * 60));
    Ok(())
}

/// One compound pass over every stake account this key is the stake authority of.
/// Returns the epoch it ran in.
fn run_compound(
    rpc: &RpcClient,
    signer: &dyn Signer,
    payer: &dyn Signer,
    only: &[Pubkey],
    send: bool,
    priority_fee: u64,
) -> Result<u64> {
    let staker = signer.pubkey();
    let epoch = rpc.get_epoch_info()?.epoch;
    let history = chain::stake_history(rpc)?;
    let accts = chain::stake_accounts(rpc, &staker)?;
    let by_key: BTreeMap<Pubkey, &StakeAcct> = accts.iter().map(|a| (a.pubkey, a)).collect();
    let helpers: BTreeSet<Pubkey> = accts
        .iter()
        .map(|a| compound::helper_address(&staker, &a.pubkey))
        .collect();
    let ctx = compound::Ctx {
        staker,
        epoch,
        history: &history,
        rent: rpc.get_minimum_balance_for_rent_exemption(chain::STAKE_ACCOUNT_SIZE as usize)?,
        min_delegation: rpc.get_stake_minimum_delegation()?,
    };
    println!(
        "stake-harvest compound   stake authority {staker}   epoch {epoch}   {}",
        if send { "SENDING" } else { "dry run" }
    );
    let mains = accts.iter().filter(|a| {
        a.staker == staker
            && a.is_staking()
            && !helpers.contains(&a.pubkey)
            && (only.is_empty() || only.contains(&a.pubkey))
    });
    let (mut acted, mut restaked, mut moved_back, mut waiting) = (0, 0u64, 0u64, Vec::new());
    for main in mains {
        let helper = by_key
            .get(&compound::helper_address(&staker, &main.pubkey))
            .copied();
        match compound::plan(main, helper, &ctx) {
            compound::Outcome::Wait { main, reason } => waiting.push((main, reason)),
            compound::Outcome::Act(p) => {
                println!("\n{} on {}", p.main, short(&p.voter));
                if p.moved_back > 0 {
                    println!(
                        "    move stake  {:>14} SOL  helper → account (last epoch's batch)",
                        sol(p.moved_back)
                    );
                }
                if p.restaked > 0 {
                    if p.create_helper {
                        println!(
                            "    create helper {} (seed {})",
                            p.helper,
                            compound::helper_seed(&p.main)
                        );
                    }
                    println!(
                        "    restake     {:>14} SOL  account → helper, delegated to the same validator",
                        sol(p.restaked)
                    );
                }
                if let Some(note) = &p.note {
                    println!("    {note}");
                }
                if execute(rpc, payer, &[signer], p.instructions, priority_fee, send)? {
                    acted += 1;
                    restaked += p.restaked;
                    moved_back += p.moved_back;
                }
            }
        }
    }
    if !waiting.is_empty() {
        println!("\nnothing to do yet:");
        for (pk, reason) in waiting.iter().take(20) {
            println!("    {}  {reason}", short(pk));
        }
        if waiting.len() > 20 {
            println!("    … {} more", waiting.len() - 20);
        }
    }
    let verb = if send { "" } else { "would " };
    println!(
        "\n{verb}restake {} SOL and move back {} SOL in {acted} transaction(s); no withdraw key used",
        sol(restaked),
        sol(moved_back)
    );
    if !send && acted > 0 {
        println!(
            "run again with --send to execute (or --send --watch to keep compounding every epoch)"
        );
    }
    Ok(epoch)
}

fn run_unstake(
    rpc: &RpcClient,
    signer: &dyn Signer,
    payer: &dyn Signer,
    accounts: &[Pubkey],
    send: bool,
    priority_fee: u64,
) -> Result<()> {
    let epoch = rpc.get_epoch_info()?.epoch;
    println!(
        "stake-harvest unstake   stake authority {}   epoch {epoch}   {}",
        signer.pubkey(),
        if send { "SENDING" } else { "dry run" }
    );
    for pk in accounts {
        let a = chain::stake_account(rpc, pk)?;
        println!("\n{pk}: {} SOL delegated", sol(a.delegated()));
        if !a.is_staking() {
            println!("    skip: not delegated (already deactivating or inactive)");
            continue;
        }
        if a.staker != signer.pubkey() {
            println!("    skip: stake authority is {}", a.staker);
            continue;
        }
        let ix = solana_stake_interface::instruction::deactivate_stake(pk, &a.staker);
        if execute(rpc, payer, &[signer], vec![ix], priority_fee, send)? {
            println!(
                "    withdrawable from epoch {} at the earliest. Jito pays epoch {epoch}'s MEV during that epoch,",
                epoch + 1
            );
            println!("    so close it with:  stake-harvest withdraw {pk} --wait --send");
        }
    }
    Ok(())
}

struct WithdrawOpts {
    send: bool,
    wait: bool,
    force: bool,
    poll_secs: u64,
    priority_fee: u64,
}

fn run_withdraw(
    rpc: &RpcClient,
    signer: &dyn Signer,
    payer: &dyn Signer,
    account: &Pubkey,
    to: Option<Pubkey>,
    o: WithdrawOpts,
) -> Result<()> {
    let withdrawer = signer.pubkey();
    let to = to.unwrap_or(withdrawer);
    let mainnet = is_mainnet(rpc)?;
    loop {
        let epoch = rpc.get_epoch_info()?.epoch;
        let history = chain::stake_history(rpc)?;
        let a = chain::stake_account(rpc, account)?;
        println!(
            "stake-harvest withdraw {account}   epoch {epoch}   {}   balance {} SOL",
            a.state(epoch),
            sol(a.lamports)
        );
        anyhow::ensure!(
            a.withdrawer == withdrawer,
            "withdraw authority is {}, not {withdrawer}",
            a.withdrawer
        );
        if a.is_staking() {
            println!("still delegated: run `stake-harvest unstake {account}` first");
            println!(
                "(to take only the idle SOL and keep staking: stake-harvest harvest --withdraw-only)"
            );
            return Ok(());
        }
        anyhow::ensure!(
            !a.locked(epoch),
            "under lockup until {:?}; the custodian must sign",
            a.lockup
        );
        let status = exit::check(rpc, &a, epoch, &history, mainnet)?;
        for (e, j) in &status.epochs {
            println!(
                "    epoch {e}  {:<4}  {}",
                if j.safe() { "ok" } else { "WAIT" },
                j.describe()
            );
        }
        if status.earning_now {
            println!(
                "    epoch {epoch}  WAIT  stake still counts this epoch; its MEV is paid during epoch {}",
                epoch + 1
            );
        }
        let safe = o.force || status.safe();
        if status.withdrawable && safe {
            println!("\nclose: withdraw all {} SOL to {to}", sol(a.lamports));
            let ix = solana_stake_interface::instruction::withdraw(
                account,
                &withdrawer,
                &to,
                a.lamports,
                None,
            );
            if execute(rpc, payer, &[signer], vec![ix], o.priority_fee, o.send)? && !o.send {
                println!("run again with --send to execute");
            }
            return Ok(());
        }
        let why = if !status.withdrawable {
            "still cooling down"
        } else {
            "Jito hasn't paid out yet"
        };
        if !o.wait {
            println!(
                "\nnot safe to close yet ({why}). Re-run later, or add --wait to close it as soon as it is."
            );
            return Ok(());
        }
        println!(
            "\nnot safe yet ({why}); checking again in {} min\n",
            o.poll_secs / 60
        );
        std::thread::sleep(std::time::Duration::from_secs(o.poll_secs.max(1)));
    }
}
