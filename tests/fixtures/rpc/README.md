# Recorded RPC response fixtures

Golden JSON-RPC result objects (the `result` member of a mainnet response)
recorded from the archive reth node (`reth/v2.12.1`). They pin the wire field
spellings the Rust conversion schema must key on — camelCase — independently of
any dependency source.

| File | Method | Provenance |
| --- | --- | --- |
| `eth_getTransactionByHash.json` | `eth_getTransactionByHash` | tx `0x6debce73e8b15dd57baeae8a03c3d71dc1107cf7d08ea0163d93a3b83083b4dc` (EIP-1559, non-empty accessList) |
| `eth_getTransactionByHash.blob.json` | `eth_getTransactionByHash` | tx `0x4e8101cab9cc809dafccd98aabf60e1bc21fa9fd4b5342baff68c7a205130256` (EIP-4844 blob fields) |
| `eth_getTransactionByHash.eip7702.json` | `eth_getTransactionByHash` | tx `0xb255859659412092fe0032b153f1db2da3aaaacb1b50dfdde1bf92488b905391` (EIP-7702 authorizationList) |
| `eth_getTransactionReceipt.json` | `eth_getTransactionReceipt` | receipt of `0x4e8101...0256` (blob gas fields and non-empty logs) |
| `eth_getBlockByNumber.json` | `eth_getBlockByNumber` | block `0x18ec6de` with `fullTransactions=true` (EIP-1559 transactions and withdrawals) |
