# Architecture and security model

This document explains how the Inowo contract holds and moves money, what it guarantees, and — just as important — what it does **not** guarantee yet. It describes the code in `src/lib.rs`; if the two disagree, the code is right and this document has a bug.

> The contract has not been audited and is deployed on Stellar **testnet** only.

## The idea in one paragraph

All USDC for an event lives in the contract, not in the organizer's wallet. Money enters through two functions (`sponsor_event`, `buy_ticket`) and leaves through three (`release_funds`, `refund_ticket`, `refund_sponsorship`). Each event has its own balance, and every movement is recorded on-chain and published as an event.

## Event lifecycle

```
              end_event (organizer)
   ┌────────┐ ───────────────────────────▶ ┌───────┐
   │ Active │                              │ Ended │   release_funds
   └────────┘ ──────────┬──────────────┐   └───────┘   (organizer)
        create_event    │ cancel_event │ expire_event
                        ▼ (organizer)  ▼ (anyone, past the funding deadline)
                            ┌───────────┐
                            │ Cancelled │   refund_ticket / refund_sponsorship
                            └───────────┘   (each claimant)
```

`Ended` and `Cancelled` are final: there is no way back to `Active`, and an ended event cannot be cancelled (or the reverse).

| Function | Who | `Active` | `Ended` | `Cancelled` |
|---|---|:-:|:-:|:-:|
| `sponsor_event` | anyone | ✅ | ❌ | ❌ |
| `buy_ticket` | anyone | ✅ | ❌ | ❌ |
| `redeem_ticket` | organizer | ✅ | ✅ | ❌ |
| `end_event` | organizer | ✅ | ❌ | ❌ |
| `cancel_event` | organizer | ✅ | ❌ | ❌ |
| `expire_event` | anyone, past `funding_deadline` with the goal unmet | ✅ | ❌ | ❌ |
| `release_funds` | organizer | ❌ | ✅ | ❌ |
| `refund_ticket` | ticket owner | ❌ | ❌ | ✅ |
| `refund_sponsorship` | sponsor | ❌ | ❌ | ✅ |

The two money-out paths are deliberately exclusive: **funds can only be released from an `Ended` event and only refunded from a `Cancelled` one.** An event can't do both, so cancelling always leaves everything that was collected available for refunds.

## Where money can move

| Direction | Function | Amount | Bookkeeping |
|---|---|---|---|
| in | `sponsor_event` | caller's choice, > 0, never past the funding goal | `balance += amount`, sponsor's running total `+= amount` |
| in | `buy_ticket` | the tier's price, never past the funding goal | `balance += price`, ticket records `price_paid` |
| out | `release_funds` | organizer's choice, > 0, ≤ `balance`, and ≤ the budget line's remaining amount | `balance -= amount`, payout recorded, the line's `released` `+= amount` |
| out | `refund_ticket` | the ticket's `price_paid` | `balance -= price_paid`, ticket marked `refunded` |
| out | `refund_sponsorship` | the sponsor's running total | `balance -= total`, running total reset to 0 |

The key invariant, which the tests check:

> For every event, `balance = sponsored + ticket sales − released − refunded`, and `balance ≥ 0`. The contract's token balance equals the sum of all event balances.

Two design choices keep this safe:

- **Refunds are pulled, not pushed.** Each ticket holder or sponsor claims their own refund. Cancelling therefore never loops over every participant, so it can't run out of resources on a large event and strand funds.
- **State is updated before tokens leave.** `release_funds` and the refund functions write the new balance, then call the token. A failed transfer aborts the whole invocation, so state is never half-updated, and Soroban doesn't allow a contract to be re-entered while it is running.

## Authorization

Every state-changing function calls `require_auth()` on the acting address first. Organizer-only functions then compare it to the `organizer` stored on the event (`Error::NotOrganizer`); refund functions compare against the ticket owner or the sponsor's recorded total. The organizer is fixed when the event is created and cannot be transferred.

There is **no admin, owner, pause switch, or upgrade function.** Nobody — including the deployer — can change the contract's code, move funds out of band, or freeze an event.

## Storage

| Key | Storage | Holds |
|---|---|---|
| `Token`, `EventCounter` | instance | the USDC token address (set once, in the constructor) and the number of events |
| `Event(id)` | persistent | organizer, metadata, goal, funding deadline, escrow `balance`, `status` |
| `Tiers(id)` | persistent | tiers with price, cap, and tickets sold |
| `TicketCounter(id)`, `Ticket(id, n)` | persistent | one entry per ticket: owner, tier, `price_paid`, `redeemed`, `refunded` |
| `SponsorshipCount(id)`, `Sponsorship(id, n)` | persistent | one entry per contribution, so a flood of tiny sponsorships can't grow a single entry past Soroban's size limit |
| `SponsorTotal(id, sponsor)` | persistent | what each sponsor is owed if the event is cancelled |
| `OwnerTicketCount(id, owner)`, `OwnerTicket(id, owner, n)` | persistent | every ticket an address has ever bought or received by transfer for an event — a history, not a live "currently owned" list |
| `BudgetLineCount(id)`, `BudgetLine(id, n)` | persistent | one entry per planned disbursement: recipient, amount, purpose, how much has been released against it |
| `BudgetedTotal(id)` | persistent | running sum of every line's `amount`, checked against `funding_goal` on `add_budget_line` |
| `PayoutCounter(id)`, `Payout(id, n)`, `TotalReleased(id)` | persistent | one entry per payout: recipient, amount, `line_id`, memo, ledger time, receipt hash + URI (once attached) |
| `OrganizerStats(organizer)` | persistent | events created/ended/cancelled, total raised/released/refunded |
| `OrganizerEventCount(organizer)`, `OrganizerEvent(organizer, n)` | persistent | one entry per event an organizer has ever created |

Soroban archives storage entries whose TTL runs out. Every write goes through the `save` helper, which extends the written entry to 120 days when fewer than 30 remain, and the instance is extended the same way. Read-only calls do not extend anything, so an event nobody has written to for 120 days can be archived (restorable, but needs a restore transaction).

## What the contract publishes

Every state change emits a contract event (see the Events table in the README), so an indexer can reconstruct an event's complete money flow without polling storage. Failed calls emit nothing.

## Trust assumptions

- **The token.** The contract trusts whichever token address it was deployed with. On testnet that's Circle's testnet USDC. A Stellar asset issuer can freeze a trustline or claw funds back; if that happens to an account or to the contract, transfers involving it fail. Inowo inherits those powers of the issuer.
- **The organizer.** See below — today this is the largest assumption.
- **The network.** Standard Stellar and Soroban assumptions.

## Known limitations

These are real, they are tracked as issues, and a few are the project's most important next steps.

1. **Money left in an ended event stays there.** After `end_event`, nothing can be refunded, and funds the organizer never releases (or never budgeted — if the published budget totals less than what was raised, or none was added) remain in escrow indefinitely.
2. **Deadline expiration requires an external call.** Passing `funding_deadline` with the goal unmet does not freeze or cancel the event automatically — someone has to call `expire_event`. Until that call lands, the event stays `Active`, so new contributions can still arrive (and even reach `funding_goal`, blocking `expire_event`) and the organizer can still call `end_event`, which checks neither `date_unix` nor `funding_goal`.
3. **Ticket purchases cannot partially cross the funding goal.** Both `sponsor_event` and `buy_ticket` reject contributions that would push `balance` past `funding_goal` (`Error::FundingGoalExceeded`). Once the remaining room under the goal is smaller than a tier's price, that tier cannot be bought even if its `supply_cap` has not been reached.
4. **Tier edits lock per tier rather than on first funding.** `add_tier`, `update_event_details`, `add_budget_line`, and `remove_budget_line` all lock once `balance > 0` (the event's first sponsorship or ticket sale). `update_tier` instead locks only when that tier's `tickets_sold > 0`, so an organizer can still change an unsold tier's name, price, or supply cap after sponsors have contributed.
5. **Removed budget lines remain as zeroed records.** `remove_budget_line` sets the line's `amount` to `0` rather than deleting it, so its ID is never reused, `budget_line_count` still includes it, and `get_budget_line` still returns `Ok` with `amount == 0` (though `release_funds` rejects any release against it with `Error::BudgetLineExceeded`).
6. **Tokens sent straight to the contract are lost.** Only `sponsor_event` and `buy_ticket` credit an event. USDC transferred to the contract address directly is not attributed to any event and cannot be recovered.
7. **The owner-ticket index is a history, not a live view.** `get_tickets_by_owner` returns every ticket an address has ever bought or received by transfer — including ones it has since transferred away. A caller has to check `get_ticket(...).owner` to confirm a returned ID is still current.

## Testing

`src/test.rs` covers every function's happy path and every error code, asserting the *exact* `Error` variant rather than just failure, plus the emitted events, storage TTL extension, and the conservation of funds across cancellation and release. When you change how money moves, extend those tests in the same PR and keep this document in step.

## Reporting a vulnerability

If you find a way to lock, steal, or miscount funds, please don't post the details in a public issue. Open an issue that says only that you have a security report and ask the maintainers for a private channel, and we'll arrange one.
