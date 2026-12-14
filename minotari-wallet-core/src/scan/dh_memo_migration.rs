//! One-off clean-up of an account's received outputs. Earlier versions kept the transaction details in the memo of an
//! output anyone who knows the wallet's address can send, and built history from them as if the wallet had written
//! them. This strips them from the stored outputs, as the scanners now do (see [`memo_for_provenance`]), deletes the
//! history built in the blocks holding such outputs, and rewinds the account's scan to the first of those blocks so
//! the next scan rebuilds it. It needs the account's view key, so it runs at scan start.

use std::collections::{BTreeSet, HashSet};

use log::{info, warn};
use minotari_scanning::exclusive_spend::{SpendProvenance, memo_for_provenance};
use rusqlite::{Connection, TransactionBehavior, named_params};
use serde::Deserialize;
use serde_rusqlite::from_rows;
use tari_common_types::transaction::TxId;
use tari_transaction_components::{key_manager::TransactionKeyManagerInterface, transaction_components::WalletOutput};
#[cfg(test)]
use tari_transaction_components::{
    key_manager::{KeyManager, SecretTransactionKeyManagerInterface},
    transaction_components::{MemoField, TransactionOutput},
};

use super::{
    exclusive_spend_migration::PAGE_SIZE,
    reorg::{self, ReorgInformation},
};
use crate::{
    db::{self, AccountRow, WalletDbResult},
    webhooks::WebhookTriggerConfig,
};

#[derive(Deserialize)]
struct StoredOutputRow {
    id: i64,
    mined_in_block_height: i64,
    rolled_back: bool,
    wallet_output_json: String,
}

/// The next page of the account's outputs, rolled back or not, with ids above `after_id`, in id order.
fn outputs_page(conn: &Connection, account_id: i64, after_id: i64) -> WalletDbResult<Vec<StoredOutputRow>> {
    let mut stmt = conn.prepare_cached(
        r#"
        SELECT id, mined_in_block_height,
               deleted_at IS NOT NULL AND deleted_in_block_height IS NOT NULL AS rolled_back, wallet_output_json
        FROM outputs
        WHERE account_id = :account_id AND id > :after_id
        ORDER BY id
        LIMIT :page_size
        "#,
    )?;
    let rows = stmt.query(named_params! {
        ":account_id": account_id,
        ":after_id": after_id,
        ":page_size": PAGE_SIZE,
    })?;
    Ok(from_rows::<StoredOutputRow>(rows).collect::<Result<Vec<_>, _>>()?)
}

fn completed_transaction_ids(conn: &Connection, account_id: i64) -> WalletDbResult<HashSet<TxId>> {
    let mut stmt = conn.prepare_cached("SELECT id FROM completed_transactions WHERE account_id = :account_id")?;
    let ids = stmt.query_map(named_params! { ":account_id": account_id }, |row| row.get::<_, i64>(0))?;
    Ok(ids
        .map(|id| id.map(|id| TxId::from(id.cast_unsigned())))
        .collect::<Result<_, _>>()?)
}

fn is_checked(conn: &Connection, account_id: i64) -> WalletDbResult<bool> {
    Ok(conn.query_row(
        "SELECT dh_memo_checked FROM accounts WHERE id = :account_id",
        named_params! { ":account_id": account_id },
        |row| row.get(0),
    )?)
}

/// Runs [`strip_received_memo_claims`] for `account` unless it already ran, loading the account's keys only if it has
/// not. For callers that serve history before any scan runs it; the caller removes the burn proof files the returned
/// rollback invalidated.
pub fn check_received_memos(
    conn: &mut Connection,
    account: &AccountRow,
    password: &str,
    webhook_config: Option<WebhookTriggerConfig>,
) -> Result<Option<ReorgInformation>, anyhow::Error> {
    if is_checked(conn, account.id)? {
        return Ok(None);
    }
    let key_manager = account.get_key_manager(password)?;
    strip_received_memo_claims(conn, account.id, &key_manager, webhook_config)
}

/// Strips the transaction details from the memos of `account_id`'s stored outputs that did not open with its own
/// view key, deletes the history built from them, and rolls the account back to the lowest block still holding one,
/// all in one transaction, once per account. Returns that rollback, to be reported after the commit.
///
/// The history deleted is every entry in the blocks the next scan reads again with such an output (those it is
/// rolled back to, and those an earlier rollback left above the highest scanned tip) except the wallet's own sends
/// (whose id is a completed transaction's), which the rescan matches as usual, and any entry listing a stripped
/// output. A rollback alone would keep the entries for the rescan to reuse, claimed details and all.
pub fn strip_received_memo_claims<KM: TransactionKeyManagerInterface>(
    conn: &mut Connection,
    account_id: i64,
    key_manager: &KM,
    webhook_config: Option<WebhookTriggerConfig>,
) -> Result<Option<ReorgInformation>, anyhow::Error> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if is_checked(&tx, account_id)? {
        return Ok(None);
    }

    // Rows a rollback removed at or above this height are found again by the next scan; ones below it are in blocks
    // already scanned again, whose history is no longer theirs. A row removed otherwise (one invalidated because the
    // wallet cannot spend it alone) is still in its block, which nothing scans again unless rolled back to
    let resume_height =
        db::get_latest_scanned_tip_block_by_account(&tx, account_id)?.map_or(0, |tip| tip.height.saturating_add(1));
    let mut stripped = HashSet::new();
    // Heights of rows not rolled back, which the rollback reads again, and of all rows whose block is read again
    let mut rewind_heights = BTreeSet::new();
    let mut heights = BTreeSet::new();
    let mut last_id = 0i64;
    loop {
        let rows = outputs_page(&tx, account_id, last_id)?;
        let Some(last) = rows.last() else {
            break;
        };
        last_id = last.id;
        for row in rows {
            // A row that cannot be checked is left as it is rather than blocking every later scan
            let output = match serde_json::from_str::<WalletOutput>(&row.wallet_output_json) {
                Ok(output) if output.payment_id().is_transaction_info() => output,
                Ok(_) => continue,
                Err(e) => {
                    warn!(output_id = row.id, error:% = e; "Received memo check: output cannot be read; leaving it");
                    continue;
                },
            };
            match key_manager.is_this_output_ours(output.commitment(), output.encrypted_data(), None) {
                Ok(true) => continue,
                Ok(false) => {},
                Err(e) => {
                    warn!(output_id = row.id, error:% = e; "Received memo check: output cannot be checked; leaving it");
                    continue;
                },
            }
            let memo = memo_for_provenance(output.payment_id().clone(), SpendProvenance::DiffieHellman);
            let mut json: serde_json::Map<String, serde_json::Value> = serde_json::from_str(&row.wallet_output_json)?;
            json.insert("payment_id".to_string(), serde_json::to_value(memo)?);
            tx.execute(
                "UPDATE outputs SET wallet_output_json = :json WHERE id = :id",
                named_params! { ":json": serde_json::to_string(&json)?, ":id": row.id },
            )?;
            tx.execute(
                "UPDATE balance_changes SET claimed_amount = NULL, claimed_fee = NULL, claimed_recipient_address = NULL
                 WHERE caused_by_output_id = :id",
                named_params! { ":id": row.id },
            )?;
            stripped.insert(output.output_hash());
            #[allow(clippy::cast_sign_loss)]
            let height = row.mined_in_block_height as u64;
            if !row.rolled_back {
                rewind_heights.insert(height);
            }
            if !row.rolled_back || height >= resume_height {
                heights.insert(height);
            }
        }
    }

    let mut deleted_entries = 0usize;
    let mut deleted_history = 0usize;
    if !stripped.is_empty() {
        let own_sends = completed_transaction_ids(&tx, account_id)?;
        for entry in db::get_displayed_transactions_by_account(&tx, account_id)? {
            let built_in_block = heights.contains(&entry.blockchain.block_height) && !own_sends.contains(&entry.id);
            if !built_in_block && !entry.details.outputs.iter().any(|o| stripped.contains(&o.hash)) {
                continue;
            }
            // Before the rollback, which would keep the entries' payment references as history
            deleted_entries = deleted_entries.saturating_add(tx.execute(
                "DELETE FROM displayed_transactions WHERE account_id = :account_id AND id = :id",
                named_params! { ":account_id": account_id, ":id": entry.id.to_string() },
            )?);
            deleted_history = deleted_history.saturating_add(tx.execute(
                "DELETE FROM payref_history WHERE account_id = :account_id AND transaction_id = :id",
                named_params! { ":account_id": account_id, ":id": entry.id.as_i64_wrapped() },
            )?);
        }
    }
    let rollback = match rewind_heights.first() {
        Some(&from_height) => Some(reorg::rollback_from_height(
            &tx,
            account_id,
            from_height,
            webhook_config,
        )?),
        None => None,
    };

    tx.execute(
        "UPDATE accounts SET dh_memo_checked = 1 WHERE id = :account_id",
        named_params! { ":account_id": account_id },
    )?;
    tx.commit()?;
    if !stripped.is_empty() {
        info!(
            target: "audit",
            account_id = account_id,
            stripped_outputs = stripped.len(),
            deleted_entries = deleted_entries,
            deleted_reference_history = deleted_history,
            rebuilt_heights:? = heights,
            rewound_to:? = rewind_heights.first();
            "Received memo check: stripped transaction details from received outputs and rewound to rebuild their history"
        );
    }
    Ok(rollback)
}

/// An output to the wallet's spend key carrying `memo`. Its encrypted data opens with the wallet's own view key when
/// `own`, as for the wallet's change, and otherwise with the Diffie-Hellman key of a fresh sender offset key, as for
/// an output anyone who knows the wallet's address can send.
#[cfg(test)]
pub(crate) fn output_with_memo(key_manager: &KeyManager, value: u64, memo: MemoField, own: bool) -> TransactionOutput {
    use tari_script::push_pubkey_script;
    use tari_transaction_components::{
        MicroMinotari,
        test_helpers::{TestParams, create_wallet_output_with_data},
        transaction_components::{EncryptedData, OutputFeatures, one_sided::public_key_to_output_encryption_key},
    };

    let wallet_output = create_wallet_output_with_data(
        push_pubkey_script(&key_manager.get_spend_key().pub_key),
        OutputFeatures::default(),
        &TestParams::new(key_manager),
        MicroMinotari(value),
        key_manager,
    )
    .unwrap();
    let mask = key_manager
        .get_private_key(wallet_output.commitment_mask_key_id())
        .unwrap();
    let mut output = wallet_output.to_transaction_output().unwrap();
    let key = if own {
        key_manager.get_private_view_key()
    } else {
        output.sender_offset_public_key = key_manager.get_random_key(None, None).unwrap().pub_key;
        let shared_secret = key_manager
            .get_diffie_hellman_shared_secret(&key_manager.get_view_key().key_id, &output.sender_offset_public_key)
            .unwrap();
        public_key_to_output_encryption_key(&shared_secret).unwrap()
    };
    output.encrypted_data =
        EncryptedData::encrypt_data(&key, &output.commitment, MicroMinotari(value), &mask, memo).unwrap();
    output
}

/// `output` as the scanner recovered it before it stripped claims: with the memo exactly as decrypted.
#[cfg(test)]
pub(crate) fn recovered_with_raw_memo(key_manager: &KeyManager, output: TransactionOutput) -> WalletOutput {
    let (mask, value, memo, _) = key_manager
        .try_output_key_recovery(
            &output.commitment,
            &output.encrypted_data,
            &output.sender_offset_public_key,
        )
        .unwrap()
        .unwrap();
    WalletOutput::new_imported(value, mask, memo, output, key_manager).unwrap()
}

#[cfg(test)]
mod tests {
    use chrono::Utc;
    use tari_common_types::{
        seeds::cipher_seed::CipherSeed,
        tari_address::TariAddress,
        types::{FixedHash, PrivateKey},
    };
    use tari_transaction_components::{
        MicroMinotari,
        key_manager::wallet_types::{SeedWordsWallet, WalletType},
        transaction_components::{OutputType, Transaction, TransactionKernel, memo_field::TxType},
    };
    use tari_utilities::hex::Hex;
    use tempfile::{TempDir, tempdir};

    use super::*;
    use crate::{
        db::{SqlitePool, create_account, get_account_by_name, init_db, insert_displayed_transaction},
        models::OutputStatus,
        transactions::{
            DisplayedTransactionBuilder, TransactionDisplayStatus, TransactionOutput as DisplayedOutput,
            idempotency::{IdempotencyBinding, IdempotencyOperation, RequestFingerprint},
        },
    };

    /// A wallet stored before the clean-up existed, with tips scanned at 50 and 100.
    fn setup() -> (TempDir, SqlitePool, i64, KeyManager) {
        let temp = tempdir().unwrap();
        let pool = init_db(temp.path().join("test.db")).unwrap();
        let conn = pool.get().unwrap();
        let wallet = WalletType::SeedWords(SeedWordsWallet::construct_new(CipherSeed::random()).unwrap());
        create_account(&conn, "test", &wallet, "pass").unwrap();
        let account = get_account_by_name(&conn, "test").unwrap().unwrap();
        conn.execute("UPDATE accounts SET dh_memo_checked = 0 WHERE id = ?1", [account.id])
            .unwrap();
        for height in [50, 100] {
            db::insert_scanned_tip_block(&conn, account.id, height, &[1u8; 32]).unwrap();
        }
        let key_manager = account.get_key_manager("pass").unwrap();
        (temp, pool, account.id, key_manager)
    }

    fn transaction_info() -> MemoField {
        MemoField::new_transaction_info(
            TariAddress::default(),
            MicroMinotari(59_999),
            MicroMinotari(0),
            false,
            TxType::Burn,
            vec![FixedHash::from([0x58; 32])],
            b"ref-42".to_vec(),
        )
        .unwrap()
    }

    /// Stores an output carrying `memo` as earlier versions did, mined at `height`; returns its row and hash.
    fn store(conn: &Connection, account_id: i64, key_manager: &KeyManager, own: bool, height: u64) -> (i64, FixedHash) {
        let output = recovered_with_raw_memo(
            key_manager,
            output_with_memo(key_manager, 1_000, transaction_info(), own),
        );
        let (id, _) = db::insert_output(
            conn,
            account_id,
            &key_manager.get_private_view_key(),
            &output.output_hash(),
            &output,
            height,
            &FixedHash::zero(),
            1_700_000_000,
            None,
            None,
            FixedHash::zero(),
            false,
        )
        .unwrap();
        (id, output.output_hash())
    }

    fn insert_entry(conn: &Connection, account_id: i64, id: TxId, height: u64, outputs: &[FixedHash]) {
        let entry = DisplayedTransactionBuilder::new()
            .account_id(account_id)
            .credits_and_debits(MicroMinotari(1), 0.into())
            .blockchain_info(height, FixedHash::zero(), Utc::now().naive_utc(), 0)
            .outputs(
                outputs
                    .iter()
                    .map(|hash| DisplayedOutput {
                        hash: *hash,
                        amount: MicroMinotari(1),
                        status: OutputStatus::Unspent,
                        mined_in_block_height: height,
                        mined_in_block_hash: FixedHash::zero(),
                        output_type: OutputType::Standard,
                        is_change: false,
                    })
                    .collect(),
            )
            // A payment reference for each listed output, as a claim's sent hashes gave one
            .sent_output_hashes(outputs.to_vec())
            .build(id)
            .unwrap();
        insert_displayed_transaction(conn, &entry).unwrap();
    }

    /// Records a send of this wallet under `id`, as `TransactionManager` does.
    fn record_own_send(conn: &Connection, account_id: i64, id: TxId) {
        let binding = IdempotencyBinding::new(
            Some("send".to_string()),
            IdempotencyOperation::SendTransaction,
            RequestFingerprint::new(IdempotencyOperation::SendTransaction),
        );
        let request_id = db::create_pending_transaction(
            conn,
            "send",
            &binding,
            account_id,
            true,
            MicroMinotari(0),
            MicroMinotari(0),
            MicroMinotari(0),
            Utc::now() + chrono::Duration::hours(1),
        )
        .unwrap();
        let transaction = Transaction::new(
            Vec::new(),
            Vec::new(),
            vec![TransactionKernel::default()],
            PrivateKey::default(),
            PrivateKey::default(),
        );
        db::create_completed_transaction(
            conn,
            account_id,
            &request_id,
            &[],
            &serde_json::to_vec(&transaction).unwrap(),
            None,
            id,
        )
        .unwrap();
    }

    fn entry_ids(conn: &Connection, account_id: i64) -> Vec<(TxId, TransactionDisplayStatus)> {
        let mut ids: Vec<_> = db::get_displayed_transactions_by_account(conn, account_id)
            .unwrap()
            .into_iter()
            .map(|entry| (entry.id, entry.status))
            .collect();
        ids.sort_by_key(|(id, _)| id.as_u64());
        ids
    }

    fn json_of(conn: &Connection, output_id: i64) -> String {
        conn.query_row(
            "SELECT wallet_output_json FROM outputs WHERE id = ?1",
            [output_id],
            |row| row.get(0),
        )
        .unwrap()
    }

    fn tip_heights(conn: &Connection, account_id: i64) -> Vec<u64> {
        let mut heights: Vec<_> = db::get_scanned_tip_blocks_by_account(conn, account_id)
            .unwrap()
            .into_iter()
            .map(|tip| tip.height)
            .collect();
        heights.sort_unstable();
        heights
    }

    fn is_checked(conn: &Connection, account_id: i64) -> bool {
        conn.query_row(
            "SELECT dh_memo_checked FROM accounts WHERE id = ?1",
            [account_id],
            |row| row.get(0),
        )
        .unwrap()
    }

    #[test]
    fn the_wallets_own_change_is_left_alone() {
        let (_temp, pool, account_id, key_manager) = setup();
        let mut conn = pool.get().unwrap();
        let (change, _) = store(&conn, account_id, &key_manager, true, 100);
        let json = json_of(&conn, change);

        assert!(
            strip_received_memo_claims(&mut conn, account_id, &key_manager, None)
                .unwrap()
                .is_none()
        );
        assert_eq!(json_of(&conn, change), json);
        assert_eq!(tip_heights(&conn, account_id), vec![50, 100]);
        assert!(is_checked(&conn, account_id));
    }

    #[test]
    fn only_the_wallets_own_sends_survive_in_a_block_holding_a_received_claim() {
        let (_temp, pool, account_id, key_manager) = setup();
        let mut conn = pool.get().unwrap();
        let (received, received_hash) = store(&conn, account_id, &key_manager, false, 100);
        // Ids above i64::MAX, which the tables store in different forms
        let own_send = TxId::from(u64::MAX - 1);
        let scan_built = TxId::from(u64::MAX - 2);
        record_own_send(&conn, account_id, own_send);
        insert_entry(&conn, account_id, own_send, 100, &[]);
        insert_entry(&conn, account_id, scan_built, 100, &[]);
        db::save_payref_history(&conn, account_id, scan_built, "stale", None).unwrap();
        // Elsewhere: one listing the received output, and one that does not
        insert_entry(&conn, account_id, TxId::from(6u64), 50, &[received_hash]);
        insert_entry(&conn, account_id, TxId::from(7u64), 50, &[FixedHash::from([3u8; 32])]);

        let rollback = strip_received_memo_claims(&mut conn, account_id, &key_manager, None)
            .unwrap()
            .expect("rolled back");

        assert_eq!(rollback.rolled_back_from_height, 100);
        let memo = serde_json::from_str::<WalletOutput>(&json_of(&conn, received))
            .unwrap()
            .payment_id()
            .clone();
        assert!(memo.is_open());
        assert_eq!(memo.get_payment_id(), b"ref-42".to_vec());
        // The rescan matches the own send's entry again, as after any rollback
        assert_eq!(
            entry_ids(&conn, account_id),
            vec![
                (TxId::from(7u64), TransactionDisplayStatus::Pending),
                (own_send, TransactionDisplayStatus::Reorganized),
            ]
        );
        assert!(
            db::get_transaction_id_by_historical_payref(&conn, account_id, "stale")
                .unwrap()
                .is_none()
        );
        assert_eq!(tip_heights(&conn, account_id), vec![50]);
        assert!(is_checked(&conn, account_id));
    }

    #[test]
    fn rolled_back_rows_only_clear_the_blocks_the_next_scan_reads_again() {
        let (_temp, pool, account_id, key_manager) = setup();
        let mut conn = pool.get().unwrap();
        // Rolled back earlier: one in a block scanned again since (below the tip at 100), one above it
        let (below, _) = store(&conn, account_id, &key_manager, false, 40);
        let (above, _) = store(&conn, account_id, &key_manager, false, 150);
        conn.execute(
            "UPDATE outputs SET deleted_at = CURRENT_TIMESTAMP, deleted_in_block_height = mined_in_block_height
             WHERE id IN (?1, ?2)",
            [below, above],
        )
        .unwrap();
        insert_entry(&conn, account_id, TxId::from(4u64), 40, &[]);
        insert_entry(&conn, account_id, TxId::from(5u64), 150, &[]);

        assert!(
            strip_received_memo_claims(&mut conn, account_id, &key_manager, None)
                .unwrap()
                .is_none(),
            "nothing to roll back"
        );

        for row in [below, above] {
            let memo = serde_json::from_str::<WalletOutput>(&json_of(&conn, row)).unwrap();
            assert!(!memo.payment_id().is_transaction_info());
        }
        assert_eq!(
            entry_ids(&conn, account_id),
            vec![(TxId::from(4u64), TransactionDisplayStatus::Pending)]
        );
        assert_eq!(tip_heights(&conn, account_id), vec![50, 100]);
        assert!(is_checked(&conn, account_id));
    }

    #[test]
    fn an_invalidated_row_is_rewound_to_like_an_active_one() {
        let (_temp, pool, account_id, key_manager) = setup();
        let mut conn = pool.get().unwrap();
        // Taken out of the funds by the exclusive spend check, not by a rollback: still in its block at 50
        let (received, received_hash) = store(&conn, account_id, &key_manager, false, 50);
        conn.execute(
            "UPDATE outputs SET status = ?1, deleted_at = CURRENT_TIMESTAMP WHERE id = ?2",
            rusqlite::params![OutputStatus::Invalid.to_string(), received],
        )
        .unwrap();
        // The entry the claim built, and the wallet's change shown as received
        insert_entry(&conn, account_id, TxId::from(4u64), 50, &[received_hash]);
        insert_entry(&conn, account_id, TxId::from(5u64), 50, &[FixedHash::from([3u8; 32])]);

        let rollback = strip_received_memo_claims(&mut conn, account_id, &key_manager, None)
            .unwrap()
            .expect("rolled back");

        assert_eq!(rollback.rolled_back_from_height, 50);
        assert!(entry_ids(&conn, account_id).is_empty());
        assert!(tip_heights(&conn, account_id).is_empty());
        // The rollback leaves it invalid
        let (status, deleted): (String, bool) = conn
            .query_row(
                "SELECT status, deleted_at IS NOT NULL FROM outputs WHERE id = ?1",
                [received],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!((status, deleted), (OutputStatus::Invalid.to_string(), true));
    }

    #[test]
    fn the_daemon_start_check_cleans_up_before_any_scan() {
        let (_temp, pool, account_id, key_manager) = setup();
        let mut conn = pool.get().unwrap();
        let (received, received_hash) = store(&conn, account_id, &key_manager, false, 100);
        insert_entry(&conn, account_id, TxId::from(4u64), 100, &[received_hash]);
        db::save_payref_history(&conn, account_id, TxId::from(4u64), "claimed", None).unwrap();
        let account = get_account_by_name(&conn, "test").unwrap().unwrap();

        let rollback = check_received_memos(&mut conn, &account, "pass", None)
            .unwrap()
            .expect("rolled back");

        assert_eq!(rollback.rolled_back_from_height, 100);
        let memo = serde_json::from_str::<WalletOutput>(&json_of(&conn, received)).unwrap();
        assert!(!memo.payment_id().is_transaction_info());
        assert!(entry_ids(&conn, account_id).is_empty());
        assert!(
            db::get_transaction_id_by_historical_payref(&conn, account_id, "claimed")
                .unwrap()
                .is_none()
        );
        assert!(is_checked(&conn, account_id));
        // Once checked, the account's keys are not loaded again
        let parses = || db::WALLET_PARSES.with(|count| count.get());
        let before = parses();
        assert!(
            check_received_memos(&mut conn, &account, "pass", None)
                .unwrap()
                .is_none()
        );
        assert_eq!(parses(), before);
    }

    #[test]
    fn an_entry_listing_a_rolled_back_row_below_the_tip_is_deleted_without_a_rollback() {
        let (_temp, pool, account_id, key_manager) = setup();
        let mut conn = pool.get().unwrap();
        let (received, received_hash) = store(&conn, account_id, &key_manager, false, 40);
        conn.execute(
            "UPDATE outputs SET deleted_at = CURRENT_TIMESTAMP, deleted_in_block_height = 40 WHERE id = ?1",
            [received],
        )
        .unwrap();
        insert_entry(&conn, account_id, TxId::from(4u64), 40, &[received_hash]);
        let entries = db::get_displayed_transactions_by_account(&conn, account_id).unwrap();
        let payref = entries
            .first()
            .and_then(|entry| entry.details.sent_payrefs.first())
            .unwrap()
            .to_hex();
        db::save_payref_history(&conn, account_id, TxId::from(4u64), &payref, None).unwrap();

        assert!(
            strip_received_memo_claims(&mut conn, account_id, &key_manager, None)
                .unwrap()
                .is_none()
        );

        assert!(entry_ids(&conn, account_id).is_empty());
        assert!(
            db::get_displayed_transactions_by_payref(&conn, account_id, &payref)
                .unwrap()
                .is_empty()
        );
        assert!(
            db::get_transaction_id_by_historical_payref(&conn, account_id, &payref)
                .unwrap()
                .is_none()
        );
        assert_eq!(tip_heights(&conn, account_id), vec![50, 100]);
        assert!(is_checked(&conn, account_id));
    }

    #[test]
    fn a_failure_before_the_commit_changes_nothing() {
        let (_temp, pool, account_id, key_manager) = setup();
        let mut conn = pool.get().unwrap();
        let (received, received_hash) = store(&conn, account_id, &key_manager, false, 100);
        insert_entry(&conn, account_id, TxId::from(5u64), 100, &[received_hash]);
        let json = json_of(&conn, received);
        conn.execute_batch(
            "CREATE TRIGGER fail_flag BEFORE UPDATE OF dh_memo_checked ON accounts
             BEGIN SELECT RAISE(ABORT, 'forced'); END;",
        )
        .unwrap();

        assert!(strip_received_memo_claims(&mut conn, account_id, &key_manager, None).is_err());

        assert_eq!(json_of(&conn, received), json);
        assert_eq!(
            entry_ids(&conn, account_id),
            vec![(TxId::from(5u64), TransactionDisplayStatus::Pending)]
        );
        assert_eq!(tip_heights(&conn, account_id), vec![50, 100]);
        assert!(!is_checked(&conn, account_id));
    }

    #[test]
    fn an_unreadable_row_is_skipped() {
        let (_temp, pool, account_id, key_manager) = setup();
        let mut conn = pool.get().unwrap();
        conn.execute(
            "INSERT INTO outputs (account_id, tx_id, output_hash, mined_in_block_hash, mined_in_block_height, value,
                                  mined_timestamp, wallet_output_json)
             VALUES (?1, 1, x'01', x'00', 100, 1, CURRENT_TIMESTAMP, '{}')",
            [account_id],
        )
        .unwrap();

        assert!(
            strip_received_memo_claims(&mut conn, account_id, &key_manager, None)
                .unwrap()
                .is_none()
        );
        assert!(is_checked(&conn, account_id));
    }

    #[test]
    fn a_new_account_starts_checked() {
        let temp = tempdir().unwrap();
        let pool = init_db(temp.path().join("test.db")).unwrap();
        let conn = pool.get().unwrap();
        let wallet = WalletType::SeedWords(SeedWordsWallet::construct_new(CipherSeed::random()).unwrap());
        create_account(&conn, "new", &wallet, "pass").unwrap();
        let account = get_account_by_name(&conn, "new").unwrap().unwrap();
        assert!(is_checked(&conn, account.id));
    }
}
