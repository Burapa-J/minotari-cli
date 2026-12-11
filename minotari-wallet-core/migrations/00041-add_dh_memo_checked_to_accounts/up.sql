-- Set once the transaction details in the memos of the account's received outputs have been stripped and the history
-- built from them rebuilt. Telling received outputs from the wallet's own needs the account's keys, so this runs when
-- a scan of the account starts rather than here.
ALTER TABLE accounts ADD COLUMN dh_memo_checked INTEGER NOT NULL DEFAULT 0;
