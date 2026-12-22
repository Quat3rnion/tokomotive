-- Batch Ledger Entries stored the Provider Key number from 1. All other Ledger
-- Entries count from 0. Only Batch accounting writes the endpoint 'batch'.
UPDATE ledger SET provider_key = provider_key - 1 WHERE endpoint = 'batch' AND provider_key >= 1;
