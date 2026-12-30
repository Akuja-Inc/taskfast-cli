# Every signing command opens its wallet session in one order

Every command that signs with the poster's or worker's wallet checks the RPC node, then opens the wallet, with whatever read decides the answer in between. `ChainConnection::connect` does the first part and `ChainConnection::unlock` the second, and they are the only public way to reach a `TempoSession`. `--dry-run` follows the same order.

## Why

With no fixed order, a wrong or dead node reads as a wallet fault, a password is asked for work that a read shows is already done, and a dry run can pass on a chain that the live run refuses.

## The order

1. **Check the node.** `connect` picks the endpoint (an explicit `--rpc-url`, or the deployment's same-host proxy for the environment's network or for a server-issued chain id), runs the endpoint guards and the env→network invariant, then asks `eth_chainId` and refuses any chain other than the one the operation targets. The answer is pinned, and every transaction is signed for it.
2. **Read what decides the answer.** Chain reads and the server reads that name a chain belong here: `obligationEscrow` for a funded bid, `getEscrow` plus `disputedAt` for a dispute timeout, `reviewWindowOf` for a legacy escrow. A command that can finish from a read finishes here.
3. **Open the wallet.** `unlock` resolves the keystore, decrypts it, runs the wallet-address preflight and picks the receipt timeout. Nothing after this point may be something a read could have settled.

## Server reads that may precede the node check

A server read that *names* the chain has to come first, because it is what the node is then checked against. `escrow sign` fetches the escrow params, `escalate sign` the dispute signing params, `escalate timeout-resolve` and `escrow submit-work`, `refund` and `payout-approval` the task, `bond post` the stake quote, `fee retry` the retry payment. All are reads; none commits anything the user would have to undo.

`post` is the one command that makes a server *write* between the node check and the unlock. `POST /task_drafts` is what produces the fee calldata the wallet signs, so it cannot move after the unlock, and signing a draft the node would reject is the thing the order exists to prevent. The node check runs in front of it instead, so a bad node leaves no orphan draft. The draft is prepared on the live path only; a dry run stops at the unlock.

## What stays after the dry-run stop

Anything that judges a deadline or needs the wallet address: `escrow sign`'s `MARGIN_SECONDS` check on `open_deadline`, its balance and allowance preflights, and `bond post`'s `getBond` and balance. A dry run reports the deadline it was served and leaves judging it to the run that would really send, so a bid near its deadline still previews as `would_sign_escrow`.

## Cost

Every run of a signing command asks the node for `eth_chainId`, dry runs included. A dry run needs a reachable node and a usable keystore, and `post --dry-run` also needs an API key, because the node is reached through the deployment's proxy.

Decided on Akuja-Inc/taskfast-cli#459.
