#![no_std]

mod budget;

use budget::load_budgeted_total;
use soroban_sdk::{
    contract, contracterror, contractevent, contractimpl, contracttype,
    token::Client as TokenClient, Address, BytesN, Env, IntoVal, String, Val, Vec,
};

// ─── Types ────────────────────────────────────────────────────────────────────

/// Input shape for a ticket tier when creating an event.
#[contracttype]
#[derive(Clone)]
pub struct TierInput {
    pub name: String,
    /// Price in USDC stroops (1 USDC = 10_000_000).
    pub price: i128,
    pub supply_cap: u32,
}

/// Stored state for a ticket tier, extended with live sales count.
#[contracttype]
#[derive(Clone)]
pub struct TicketTier {
    pub name: String,
    pub price: i128,
    pub supply_cap: u32,
    pub tickets_sold: u32,
}

#[contracttype]
#[derive(Clone, PartialEq, Debug)]
pub enum EventStatus {
    Active,
    Ended,
    Cancelled,
}

#[contracttype]
#[derive(Clone)]
pub struct Event {
    pub organizer: Address,
    pub name: String,
    pub description: String,
    pub venue: String,
    /// Unix timestamp of the event date.
    pub date_unix: u64,
    /// Funding goal in USDC stroops.
    pub funding_goal: i128,
    /// Unix timestamp by which `funding_goal` must be reached, or anyone can
    /// call `expire_event`. Always in the future at creation and on or
    /// before `date_unix`.
    pub funding_deadline: u64,
    /// Current USDC balance held by the contract for this event.
    pub balance: i128,
    pub status: EventStatus,
}

/// On-chain proof of ticket ownership.
#[contracttype]
#[derive(Clone)]
pub struct Ticket {
    pub event_id: u32,
    pub tier_index: u32,
    pub owner: Address,
    pub redeemed: bool,
    /// USDC stroops paid, returned in full if the event is cancelled.
    pub price_paid: i128,
    pub refunded: bool,
}

/// A public sponsorship contribution record.
#[contracttype]
#[derive(Clone)]
pub struct Sponsorship {
    pub sponsor: Address,
    pub amount: i128,
}

/// A public record of funds released from an event's escrow.
#[contracttype]
#[derive(Clone)]
pub struct Payout {
    pub recipient: Address,
    pub amount: i128,
    /// Which budget line authorized this payout. Stored directly rather
    /// than left to only the `funds_released` event, so a client reading
    /// payouts can always see what budgeted it without an indexer.
    pub line_id: u32,
    /// What the payout is for, e.g. "Sound crew" — required so every
    /// disbursement explains itself next to the contributions it spends.
    pub memo: String,
    /// Ledger timestamp of the release.
    pub timestamp: u64,
    /// SHA-256 of a receipt document proving what the payout was spent on.
    /// Settable once via `attach_receipt`, after the payout is made.
    pub receipt_hash: Option<BytesN<32>>,
    /// Where to find the receipt document itself, e.g. an IPFS CID. The hash
    /// above is what proves it matches; this is just how to find it.
    pub receipt_uri: Option<String>,
}

/// A planned disbursement, published before anyone funds the event so
/// sponsors see where their money will go before they pay. `release_funds`
/// can only pay out against a line, never more than `amount` in total.
#[contracttype]
#[derive(Clone)]
pub struct BudgetLine {
    pub recipient: Address,
    pub amount: i128,
    pub purpose: String,
    /// Total released against this line so far, across every call.
    pub released: i128,
}

/// An organizer's on-chain track record, updated by every function that
/// touches money or an event's lifecycle. A public history of delivering
/// events and handling money well is what earns sponsor trust.
#[contracttype]
#[derive(Clone)]
pub struct OrganizerStats {
    pub events_created: u32,
    pub events_ended: u32,
    pub events_cancelled: u32,
    /// Total USDC ever contributed (sponsorships + ticket sales) across all
    /// of this organizer's events, regardless of what happened to it since.
    pub total_raised: i128,
    pub total_released: i128,
    pub total_refunded: i128,
}

// ─── Errors ───────────────────────────────────────────────────────────────────

/// Error codes are part of the contract's public interface — clients match on
/// the numeric value, so never renumber or reuse an existing code.
#[contracterror]
#[derive(Copy, Clone, Debug, Eq, PartialEq, PartialOrd, Ord)]
#[repr(u32)]
pub enum Error {
    /// Reserved: setup now happens in the constructor, which cannot run twice.
    AlreadyInitialized = 1,
    NotInitialized = 2,
    EventNotFound = 3,
    TicketNotFound = 4,
    NotOrganizer = 5,
    EventNotActive = 6,
    NoTiers = 7,
    InvalidFundingGoal = 8,
    InvalidTierPrice = 9,
    InvalidSupplyCap = 10,
    InvalidTier = 11,
    TierSoldOut = 12,
    AlreadyRedeemed = 13,
    InvalidAmount = 14,
    EventNotCancelled = 15,
    NotTicketOwner = 16,
    AlreadyRefunded = 17,
    NothingToRefund = 18,
    EventNotEnded = 19,
    InsufficientFunds = 20,
    InvalidMemo = 21,
    PayoutNotFound = 22,
    TransferToSelf = 23,
    ReceiptAlreadyAttached = 24,
    InvalidReceiptUri = 25,
    /// The funding deadline isn't in the future, or is after the event date.
    InvalidFundingDeadline = 26,
    FundingDeadlineNotPassed = 27,
    FundingGoalReached = 28,
    /// Budget lines can only be added before the event's first sponsorship
    /// or ticket sale, so sponsors always see the final budget before paying.
    BudgetLocked = 29,
    BudgetLineNotFound = 30,
    /// The release would push this line's total past its budgeted amount.
    BudgetLineExceeded = 31,
    /// This budget line would push the event's total published budget past
    /// its funding goal — a budget sponsors can never fully fund.
    BudgetExceedsGoal = 32,
    /// `update_tier` was called on a tier that already has a sale — a
    /// buyer who paid under the old terms should never have them change.
    TierLocked = 33,
    /// A sponsorship or ticket sale would push the event's balance past its
    /// funding goal — the goal is also the ceiling, not just a target.
    FundingGoalExceeded = 34,
    /// `update_event_details` was called after the event's first
    /// sponsorship or ticket sale — a sponsor who already funded the event
    /// described this way should never have that description change.
    EventDetailsLocked = 35,
    /// `add_tier` was called after the event's first sponsorship or ticket
    /// sale — the tiers a buyer sees before paying can't change afterward.
    TiersLocked = 36,
}

// ─── Contract events ──────────────────────────────────────────────────────────
//
// Every state change emits an event so indexers can follow an event's full
// money flow without polling contract storage.

/// Published when an organizer successfully creates a new event.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EventCreated {
    #[topic]
    pub event_id: u32,
    #[topic]
    pub organizer: Address,
    pub funding_goal: i128,
    pub date_unix: u64,
}

/// Published when a sponsor successfully contributes USDC to an event.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Sponsored {
    #[topic]
    pub event_id: u32,
    #[topic]
    pub sponsor: Address,
    pub amount: i128,
}

/// Published when a buyer successfully purchases a ticket in a tier.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TicketPurchased {
    #[topic]
    pub event_id: u32,
    #[topic]
    pub buyer: Address,
    pub ticket_id: u32,
    pub tier_index: u32,
    pub price: i128,
}

/// Published when a ticket owner transfers their ticket to another address.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TicketTransferred {
    #[topic]
    pub event_id: u32,
    #[topic]
    pub from: Address,
    pub to: Address,
    pub ticket_id: u32,
}

/// Published when an organizer adds a new ticket tier to an event.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TierAdded {
    #[topic]
    pub event_id: u32,
    pub tier_index: u32,
    pub name: String,
    pub price: i128,
    pub supply_cap: u32,
}

/// Published when an organizer updates a tier's name, price, or supply cap.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TierUpdated {
    #[topic]
    pub event_id: u32,
    pub tier_index: u32,
}

/// Published when an organizer updates an event's name, description, or venue.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EventDetailsUpdated {
    #[topic]
    pub event_id: u32,
}

/// Published when an organizer checks in (redeems) a ticket at the door.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TicketRedeemed {
    #[topic]
    pub event_id: u32,
    pub ticket_id: u32,
}

/// Published when an organizer closes an event, transitioning it from Active to Ended.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EventEnded {
    #[topic]
    pub event_id: u32,
    pub balance: i128,
}

/// Published when an organizer cancels an active event.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EventCancelled {
    #[topic]
    pub event_id: u32,
    pub balance: i128,
}

/// Published when `expire_event` cancels an event that missed its funding
/// deadline — distinct from `EventCancelled` (an organizer's own choice) so
/// indexers can tell the two apart.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EventExpired {
    #[topic]
    pub event_id: u32,
    pub balance: i128,
}

/// Published when a ticket owner successfully claims a refund for a cancelled event.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TicketRefunded {
    #[topic]
    pub event_id: u32,
    #[topic]
    pub owner: Address,
    pub ticket_id: u32,
    pub amount: i128,
}

/// Published when a sponsor successfully claims back their contribution to a cancelled event.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SponsorshipRefunded {
    #[topic]
    pub event_id: u32,
    #[topic]
    pub sponsor: Address,
    pub amount: i128,
}

/// Published when the organizer successfully releases funds from an event's escrow against a budget line.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FundsReleased {
    #[topic]
    pub event_id: u32,
    #[topic]
    pub recipient: Address,
    pub payout_id: u32,
    pub line_id: u32,
    pub amount: i128,
    pub memo: String,
}

/// Published when an organizer publishes a planned disbursement, before
/// anyone has funded the event.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BudgetLineAdded {
    #[topic]
    pub event_id: u32,
    pub line_id: u32,
    pub recipient: Address,
    pub amount: i128,
    pub purpose: String,
}

/// Published when an organizer removes a published budget line before anyone has funded the event.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BudgetLineRemoved {
    #[topic]
    pub event_id: u32,
    pub line_id: u32,
}

/// Published when an organizer attaches a receipt hash to a released payout.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReceiptAttached {
    #[topic]
    pub event_id: u32,
    pub payout_id: u32,
    pub receipt_hash: BytesN<32>,
}

// ─── Storage keys ─────────────────────────────────────────────────────────────

#[contracttype]
pub enum DataKey {
    Token,
    EventCounter,
    Event(u32),
    Tiers(u32),
    TicketCounter(u32),
    Ticket(u32, u32),
    SponsorshipCount(u32),
    /// One entry per contribution so the public history can grow without a
    /// single storage entry hitting Soroban's size limit (see MAX_SPONSORSHIP_PAGE).
    Sponsorship(u32, u32),
    /// Running total a sponsor has contributed to an event, owed back on cancellation.
    SponsorTotal(u32, Address),
    PayoutCounter(u32),
    /// One entry per payout so the history can grow without hitting entry size limits.
    Payout(u32, u32),
    TotalReleased(u32),
    OwnerTicketCount(u32, Address),
    /// One entry per ticket an address has ever bought or received by
    /// transfer for an event — a history, not a live "currently owned" list.
    /// See `get_tickets_by_owner`.
    OwnerTicket(u32, Address, u32),
    OrganizerStats(Address),
    OrganizerEventCount(Address),
    /// One entry per event an organizer has ever created, so the list can
    /// grow without hitting entry size limits. See `get_organizer_events`.
    OrganizerEvent(Address, u32),
    BudgetLineCount(u32),
    /// One entry per budget line so the budget can grow without hitting
    /// entry size limits. See `get_budget_line`.
    BudgetLine(u32, u32),
    /// Running sum of every budget line's `amount`, checked against the
    /// event's `funding_goal` on `add_budget_line` so the published budget
    /// can never promise more than the event could ever fully fund.
    BudgetedTotal(u32),
}

/// Upper bound on a payout memo, in bytes, to keep payout entries small.
pub const MAX_MEMO_LEN: u32 = 200;

/// Upper bound on a receipt URI, in bytes — long enough for an IPFS CID or a
/// short URL, not a full document.
pub const MAX_RECEIPT_URI_LEN: u32 = 200;

/// Most ticket IDs `get_tickets_by_owner` returns in one call, regardless of
/// the requested `limit`, so a page always has a bounded, predictable cost.
pub const MAX_OWNER_TICKET_PAGE: u32 = 50;

/// Most sponsorships `get_sponsorships` returns in one call, regardless of
/// the requested `limit`, so a page always has a bounded, predictable cost.
pub const MAX_SPONSORSHIP_PAGE: u32 = 50;

/// Most event IDs `get_organizer_events` returns in one call, regardless of
/// the requested `limit`, so a page always has a bounded, predictable cost.
pub const MAX_ORGANIZER_EVENTS_PAGE: u32 = 50;

// ─── Storage helpers ──────────────────────────────────────────────────────────

const DAY_IN_LEDGERS: u32 = 17_280;
// Entries are extended back to TTL_EXTEND_TO whenever they are written and
// have fewer than TTL_THRESHOLD ledgers left, so active events never archive.
const TTL_THRESHOLD: u32 = 30 * DAY_IN_LEDGERS;
const TTL_EXTEND_TO: u32 = 120 * DAY_IN_LEDGERS;

fn bump_instance(env: &Env) {
    env.storage()
        .instance()
        .extend_ttl(TTL_THRESHOLD, TTL_EXTEND_TO);
}

fn save<V: IntoVal<Env, Val>>(env: &Env, key: &DataKey, value: &V) {
    env.storage().persistent().set(key, value);
    env.storage()
        .persistent()
        .extend_ttl(key, TTL_THRESHOLD, TTL_EXTEND_TO);
}

fn load_token(env: &Env) -> Result<Address, Error> {
    env.storage()
        .instance()
        .get(&DataKey::Token)
        .ok_or(Error::NotInitialized)
}

fn load_event(env: &Env, event_id: u32) -> Result<Event, Error> {
    env.storage()
        .persistent()
        .get(&DataKey::Event(event_id))
        .ok_or(Error::EventNotFound)
}

fn require_event_exists(env: &Env, event_id: u32) -> Result<(), Error> {
    if env.storage().persistent().has(&DataKey::Event(event_id)) {
        Ok(())
    } else {
        Err(Error::EventNotFound)
    }
}

fn load_tiers(env: &Env, event_id: u32) -> Result<Vec<TicketTier>, Error> {
    env.storage()
        .persistent()
        .get(&DataKey::Tiers(event_id))
        .ok_or(Error::EventNotFound)
}

fn load_sponsor_total(env: &Env, event_id: u32, sponsor: &Address) -> i128 {
    env.storage()
        .persistent()
        .get(&DataKey::SponsorTotal(event_id, sponsor.clone()))
        .unwrap_or(0)
}

fn load_ticket(env: &Env, event_id: u32, ticket_id: u32) -> Result<Ticket, Error> {
    env.storage()
        .persistent()
        .get(&DataKey::Ticket(event_id, ticket_id))
        .ok_or(Error::TicketNotFound)
}

fn load_u32(env: &Env, key: &DataKey) -> u32 {
    env.storage().persistent().get(key).unwrap_or(0)
}

/// Records that `owner` has held `ticket_id` for `event_id`, called on both
/// `buy_ticket` and `transfer_ticket` so the history follows the ticket.
fn append_owner_ticket(env: &Env, event_id: u32, owner: &Address, ticket_id: u32) {
    let index = load_u32(env, &DataKey::OwnerTicketCount(event_id, owner.clone()));
    save(
        env,
        &DataKey::OwnerTicketCount(event_id, owner.clone()),
        &(index + 1),
    );
    save(
        env,
        &DataKey::OwnerTicket(event_id, owner.clone(), index),
        &ticket_id,
    );
}

fn load_organizer_stats(env: &Env, organizer: &Address) -> OrganizerStats {
    env.storage()
        .persistent()
        .get(&DataKey::OrganizerStats(organizer.clone()))
        .unwrap_or(OrganizerStats {
            events_created: 0,
            events_ended: 0,
            events_cancelled: 0,
            total_raised: 0,
            total_released: 0,
            total_refunded: 0,
        })
}

fn save_organizer_stats(env: &Env, organizer: &Address, stats: &OrganizerStats) {
    save(env, &DataKey::OrganizerStats(organizer.clone()), stats);
}

/// Records that `organizer` created `event_id`, so `get_organizer_events` can
/// list every event an organizer has ever run.
fn append_organizer_event(env: &Env, organizer: &Address, event_id: u32) {
    let index = load_u32(env, &DataKey::OrganizerEventCount(organizer.clone()));
    save(
        env,
        &DataKey::OrganizerEventCount(organizer.clone()),
        &(index + 1),
    );
    save(
        env,
        &DataKey::OrganizerEvent(organizer.clone(), index),
        &event_id,
    );
}

fn load_total_released(env: &Env, event_id: u32) -> i128 {
    env.storage()
        .persistent()
        .get(&DataKey::TotalReleased(event_id))
        .unwrap_or(0)
}

fn pay_out(env: &Env, to: &Address, amount: i128) -> Result<(), Error> {
    TokenClient::new(env, &load_token(env)?).transfer(&env.current_contract_address(), to, &amount);
    Ok(())
}

// Skipped clippy::pedantic: keeping `&Address` matches Soroban SDK conventions across helpers.
fn require_organizer(event: &Event, organizer: &Address) -> Result<(), Error> {
    if event.organizer != *organizer {
        return Err(Error::NotOrganizer);
    }
    Ok(())
}

fn require_active(event: &Event) -> Result<(), Error> {
    if event.status != EventStatus::Active {
        return Err(Error::EventNotActive);
    }
    Ok(())
}

// ─── Contract ─────────────────────────────────────────────────────────────────

#[contract]
pub struct InowoContract;

#[contractimpl]
impl InowoContract {
    /// Runs once, atomically with deployment: records the USDC token contract
    /// address. Doing this in the constructor means no one can front-run setup.
    pub fn __constructor(env: Env, token: Address) {
        env.storage().instance().set(&DataKey::Token, &token);
        env.storage().instance().set(&DataKey::EventCounter, &0u32);
        bump_instance(&env);
    }

    /// Organizer creates a new event with one or more ticket tiers.
    /// Returns the new event ID.
    #[allow(clippy::too_many_arguments)]
    pub fn create_event(
        env: Env,
        organizer: Address,
        name: String,
        description: String,
        venue: String,
        date_unix: u64,
        funding_goal: i128,
        funding_deadline: u64,
        tiers: Vec<TierInput>,
    ) -> Result<u32, Error> {
        organizer.require_auth();

        if tiers.is_empty() {
            return Err(Error::NoTiers);
        }
        if funding_goal <= 0 {
            return Err(Error::InvalidFundingGoal);
        }
        if funding_deadline <= env.ledger().timestamp() || funding_deadline > date_unix {
            return Err(Error::InvalidFundingDeadline);
        }
        for t in tiers.iter() {
            if t.price <= 0 {
                return Err(Error::InvalidTierPrice);
            }
            if t.supply_cap == 0 {
                return Err(Error::InvalidSupplyCap);
            }
        }

        bump_instance(&env);
        let event_id: u32 = env
            .storage()
            .instance()
            .get(&DataKey::EventCounter)
            .unwrap_or(0);
        env.storage()
            .instance()
            .set(&DataKey::EventCounter, &(event_id + 1));

        save(
            &env,
            &DataKey::Event(event_id),
            &Event {
                organizer: organizer.clone(),
                name,
                description,
                venue,
                date_unix,
                funding_goal,
                funding_deadline,
                balance: 0,
                status: EventStatus::Active,
            },
        );

        let mut tier_list: Vec<TicketTier> = Vec::new(&env);
        for t in tiers.iter() {
            tier_list.push_back(TicketTier {
                name: t.name,
                price: t.price,
                supply_cap: t.supply_cap,
                tickets_sold: 0,
            });
        }
        save(&env, &DataKey::Tiers(event_id), &tier_list);
        save(&env, &DataKey::TicketCounter(event_id), &0u32);

        let mut stats = load_organizer_stats(&env, &organizer);
        stats.events_created += 1;
        save_organizer_stats(&env, &organizer, &stats);
        append_organizer_event(&env, &organizer, event_id);

        EventCreated {
            event_id,
            organizer,
            funding_goal,
            date_unix,
        }
        .publish(&env);

        Ok(event_id)
    }

    /// Buyer purchases a ticket in a given tier.
    /// Transfers `tier.price` USDC from buyer to this contract.
    /// Returns the new ticket ID.
    pub fn buy_ticket(
        env: Env,
        buyer: Address,
        event_id: u32,
        tier_index: u32,
    ) -> Result<u32, Error> {
        buyer.require_auth();

        let mut event = load_event(&env, event_id)?;
        require_active(&event)?;

        let mut tiers = load_tiers(&env, event_id)?;
        let mut tier = tiers.get(tier_index).ok_or(Error::InvalidTier)?;
        if tier.tickets_sold >= tier.supply_cap {
            return Err(Error::TierSoldOut);
        }

        let price = tier.price;
        if event.balance + price > event.funding_goal {
            return Err(Error::FundingGoalExceeded);
        }
        TokenClient::new(&env, &load_token(&env)?).transfer(
            &buyer,
            env.current_contract_address(),
            &price,
        );

        tier.tickets_sold += 1;
        tiers.set(tier_index, tier);
        save(&env, &DataKey::Tiers(event_id), &tiers);

        event.balance += price;
        save(&env, &DataKey::Event(event_id), &event);

        let mut stats = load_organizer_stats(&env, &event.organizer);
        stats.total_raised += price;
        save_organizer_stats(&env, &event.organizer, &stats);

        let ticket_id: u32 = env
            .storage()
            .persistent()
            .get(&DataKey::TicketCounter(event_id))
            .unwrap_or(0);
        save(&env, &DataKey::TicketCounter(event_id), &(ticket_id + 1));

        save(
            &env,
            &DataKey::Ticket(event_id, ticket_id),
            &Ticket {
                event_id,
                tier_index,
                owner: buyer.clone(),
                redeemed: false,
                price_paid: price,
                refunded: false,
            },
        );
        append_owner_ticket(&env, event_id, &buyer, ticket_id);

        TicketPurchased {
            event_id,
            buyer,
            ticket_id,
            tier_index,
            price,
        }
        .publish(&env);

        Ok(ticket_id)
    }

    /// Organizer publishes an additional ticket tier before anyone has
    /// sponsored the event or bought a ticket. Only while `Active` and
    /// before the first contribution — same gating as `add_budget_line`,
    /// so the tiers a buyer sees before paying can't change afterward.
    /// Returns the new tier's index.
    pub fn add_tier(
        env: Env,
        organizer: Address,
        event_id: u32,
        name: String,
        price: i128,
        supply_cap: u32,
    ) -> Result<u32, Error> {
        organizer.require_auth();

        let event = load_event(&env, event_id)?;
        require_organizer(&event, &organizer)?;
        require_active(&event)?;
        if event.balance > 0 {
            return Err(Error::TiersLocked);
        }
        if price <= 0 {
            return Err(Error::InvalidTierPrice);
        }
        if supply_cap == 0 {
            return Err(Error::InvalidSupplyCap);
        }

        let mut tiers = load_tiers(&env, event_id)?;
        let tier_index = tiers.len();
        tiers.push_back(TicketTier {
            name: name.clone(),
            price,
            supply_cap,
            tickets_sold: 0,
        });
        save(&env, &DataKey::Tiers(event_id), &tiers);

        TierAdded {
            event_id,
            tier_index,
            name,
            price,
            supply_cap,
        }
        .publish(&env);
        Ok(tier_index)
    }

    /// Organizer corrects a tier's name, price, or supply cap before anyone
    /// has bought a ticket in it. Only while the event is `Active` and that
    /// tier has no sale yet — a buyer who already paid under the old terms
    /// should never have them change underneath them.
    pub fn update_tier(
        env: Env,
        organizer: Address,
        event_id: u32,
        tier_index: u32,
        name: String,
        price: i128,
        supply_cap: u32,
    ) -> Result<(), Error> {
        organizer.require_auth();

        let event = load_event(&env, event_id)?;
        require_organizer(&event, &organizer)?;
        require_active(&event)?;
        if price <= 0 {
            return Err(Error::InvalidTierPrice);
        }
        if supply_cap == 0 {
            return Err(Error::InvalidSupplyCap);
        }

        let mut tiers = load_tiers(&env, event_id)?;
        let mut tier = tiers.get(tier_index).ok_or(Error::InvalidTier)?;
        if tier.tickets_sold > 0 {
            return Err(Error::TierLocked);
        }

        tier.name = name;
        tier.price = price;
        tier.supply_cap = supply_cap;
        tiers.set(tier_index, tier);
        save(&env, &DataKey::Tiers(event_id), &tiers);

        TierUpdated {
            event_id,
            tier_index,
        }
        .publish(&env);
        Ok(())
    }

    /// Organizer corrects an event's name, description, or venue before
    /// anyone has sponsored it or bought a ticket. Only while `Active` and
    /// before the first contribution — a sponsor who already funded the
    /// event described this way should never have that description change.
    pub fn update_event_details(
        env: Env,
        organizer: Address,
        event_id: u32,
        name: String,
        description: String,
        venue: String,
    ) -> Result<(), Error> {
        organizer.require_auth();

        let mut event = load_event(&env, event_id)?;
        require_organizer(&event, &organizer)?;
        require_active(&event)?;
        if event.balance > 0 {
            return Err(Error::EventDetailsLocked);
        }

        event.name = name;
        event.description = description;
        event.venue = venue;
        save(&env, &DataKey::Event(event_id), &event);

        EventDetailsUpdated { event_id }.publish(&env);
        Ok(())
    }

    /// The current owner hands a ticket to another address, e.g. when they can
    /// no longer attend. Only possible while the event is `Active` and the
    /// ticket has not been checked in.
    ///
    /// The ticket keeps its `price_paid`, so if the event is later cancelled the
    /// refund goes to whoever owns the ticket at that point.
    pub fn transfer_ticket(
        env: Env,
        from: Address,
        event_id: u32,
        ticket_id: u32,
        to: Address,
    ) -> Result<(), Error> {
        from.require_auth();

        let event = load_event(&env, event_id)?;
        require_active(&event)?;

        let mut ticket = load_ticket(&env, event_id, ticket_id)?;
        if ticket.owner != from {
            return Err(Error::NotTicketOwner);
        }
        if ticket.redeemed {
            return Err(Error::AlreadyRedeemed);
        }
        if to == from {
            return Err(Error::TransferToSelf);
        }

        ticket.owner = to.clone();
        save(&env, &DataKey::Ticket(event_id, ticket_id), &ticket);
        append_owner_ticket(&env, event_id, &to, ticket_id);

        TicketTransferred {
            event_id,
            from,
            to,
            ticket_id,
        }
        .publish(&env);
        Ok(())
    }

    /// Organizer checks in (redeems) a ticket at the door.
    pub fn redeem_ticket(
        env: Env,
        organizer: Address,
        event_id: u32,
        ticket_id: u32,
    ) -> Result<(), Error> {
        organizer.require_auth();

        let event = load_event(&env, event_id)?;
        require_organizer(&event, &organizer)?;
        if event.status == EventStatus::Cancelled {
            return Err(Error::EventNotActive);
        }

        let mut ticket = load_ticket(&env, event_id, ticket_id)?;
        if ticket.redeemed {
            return Err(Error::AlreadyRedeemed);
        }

        ticket.redeemed = true;
        save(&env, &DataKey::Ticket(event_id, ticket_id), &ticket);

        TicketRedeemed {
            event_id,
            ticket_id,
        }
        .publish(&env);
        Ok(())
    }

    /// Sponsor contributes USDC to an event.
    /// Contribution is recorded publicly against the sponsor's address.
    pub fn sponsor_event(
        env: Env,
        sponsor: Address,
        event_id: u32,
        amount: i128,
    ) -> Result<(), Error> {
        sponsor.require_auth();

        if amount <= 0 {
            return Err(Error::InvalidAmount);
        }

        let mut event = load_event(&env, event_id)?;
        require_active(&event)?;
        if event.balance + amount > event.funding_goal {
            return Err(Error::FundingGoalExceeded);
        }

        TokenClient::new(&env, &load_token(&env)?).transfer(
            &sponsor,
            env.current_contract_address(),
            &amount,
        );

        let index = load_u32(&env, &DataKey::SponsorshipCount(event_id));
        save(&env, &DataKey::SponsorshipCount(event_id), &(index + 1));
        save(
            &env,
            &DataKey::Sponsorship(event_id, index),
            &Sponsorship {
                sponsor: sponsor.clone(),
                amount,
            },
        );

        let total = load_sponsor_total(&env, event_id, &sponsor) + amount;
        save(
            &env,
            &DataKey::SponsorTotal(event_id, sponsor.clone()),
            &total,
        );

        event.balance += amount;
        save(&env, &DataKey::Event(event_id), &event);

        let mut stats = load_organizer_stats(&env, &event.organizer);
        stats.total_raised += amount;
        save_organizer_stats(&env, &event.organizer, &stats);

        Sponsored {
            event_id,
            sponsor,
            amount,
        }
        .publish(&env);
        Ok(())
    }

    /// Organizer closes an event, preventing further ticket sales and sponsorships.
    /// Status transitions from Active → Ended.
    pub fn end_event(env: Env, organizer: Address, event_id: u32) -> Result<(), Error> {
        organizer.require_auth();

        let mut event = load_event(&env, event_id)?;
        require_organizer(&event, &organizer)?;
        require_active(&event)?;

        event.status = EventStatus::Ended;
        save(&env, &DataKey::Event(event_id), &event);

        let mut stats = load_organizer_stats(&env, &organizer);
        stats.events_ended += 1;
        save_organizer_stats(&env, &organizer, &stats);

        EventEnded {
            event_id,
            balance: event.balance,
        }
        .publish(&env);
        Ok(())
    }

    /// Organizer cancels an active event (Active → Cancelled). Sales and
    /// sponsorships stop, and every ticket holder and sponsor can claim a
    /// full refund. Funds can only be released after an event *ends*, so a
    /// cancelled event always still holds everything it collected.
    pub fn cancel_event(env: Env, organizer: Address, event_id: u32) -> Result<(), Error> {
        organizer.require_auth();

        let mut event = load_event(&env, event_id)?;
        require_organizer(&event, &organizer)?;
        require_active(&event)?;

        event.status = EventStatus::Cancelled;
        save(&env, &DataKey::Event(event_id), &event);

        let mut stats = load_organizer_stats(&env, &organizer);
        stats.events_cancelled += 1;
        save_organizer_stats(&env, &organizer, &stats);

        EventCancelled {
            event_id,
            balance: event.balance,
        }
        .publish(&env);
        Ok(())
    }

    /// Anyone can cancel an event that missed its funding deadline — no
    /// auth required, since it's enforcing a promise made to sponsors, not
    /// acting on the organizer's behalf. "Raised" is the event's current
    /// balance: sponsorships and ticket sales still held, since nothing can
    /// be refunded or released while an event is `Active`.
    pub fn expire_event(env: Env, event_id: u32) -> Result<(), Error> {
        let mut event = load_event(&env, event_id)?;
        require_active(&event)?;
        if env.ledger().timestamp() <= event.funding_deadline {
            return Err(Error::FundingDeadlineNotPassed);
        }
        if event.balance >= event.funding_goal {
            return Err(Error::FundingGoalReached);
        }

        event.status = EventStatus::Cancelled;
        save(&env, &DataKey::Event(event_id), &event);

        let mut stats = load_organizer_stats(&env, &event.organizer);
        stats.events_cancelled += 1;
        save_organizer_stats(&env, &event.organizer, &stats);

        EventExpired {
            event_id,
            balance: event.balance,
        }
        .publish(&env);
        Ok(())
    }

    /// Ticket owner claims back the price paid for a ticket to a cancelled event.
    ///
    /// Refunds are pulled by each holder rather than pushed by the organizer,
    /// so cancelling never has to loop over every ticket in one transaction.
    pub fn refund_ticket(
        env: Env,
        owner: Address,
        event_id: u32,
        ticket_id: u32,
    ) -> Result<i128, Error> {
        owner.require_auth();

        let mut event = load_event(&env, event_id)?;
        if event.status != EventStatus::Cancelled {
            return Err(Error::EventNotCancelled);
        }

        let mut ticket = load_ticket(&env, event_id, ticket_id)?;
        if ticket.owner != owner {
            return Err(Error::NotTicketOwner);
        }
        if ticket.refunded {
            return Err(Error::AlreadyRefunded);
        }

        let amount = ticket.price_paid;
        ticket.refunded = true;
        save(&env, &DataKey::Ticket(event_id, ticket_id), &ticket);
        event.balance -= amount;
        save(&env, &DataKey::Event(event_id), &event);

        let mut stats = load_organizer_stats(&env, &event.organizer);
        stats.total_refunded += amount;
        save_organizer_stats(&env, &event.organizer, &stats);

        pay_out(&env, &owner, amount)?;

        TicketRefunded {
            event_id,
            owner,
            ticket_id,
            amount,
        }
        .publish(&env);
        Ok(amount)
    }

    /// Sponsor claims back everything they contributed to a cancelled event.
    pub fn refund_sponsorship(env: Env, sponsor: Address, event_id: u32) -> Result<i128, Error> {
        sponsor.require_auth();

        let mut event = load_event(&env, event_id)?;
        if event.status != EventStatus::Cancelled {
            return Err(Error::EventNotCancelled);
        }

        let amount = load_sponsor_total(&env, event_id, &sponsor);
        if amount == 0 {
            return Err(Error::NothingToRefund);
        }

        save(
            &env,
            &DataKey::SponsorTotal(event_id, sponsor.clone()),
            &0i128,
        );
        event.balance -= amount;
        save(&env, &DataKey::Event(event_id), &event);

        let mut stats = load_organizer_stats(&env, &event.organizer);
        stats.total_refunded += amount;
        save_organizer_stats(&env, &event.organizer, &stats);

        pay_out(&env, &sponsor, amount)?;

        SponsorshipRefunded {
            event_id,
            sponsor,
            amount,
        }
        .publish(&env);
        Ok(amount)
    }

    /// Organizer publishes a planned disbursement — who gets paid, how
    /// much, and for what — before anyone has funded the event. Only
    /// allowed while `Active` and before the first sponsorship or ticket
    /// sale, so the budget a sponsor sees before paying can't change
    /// afterward. The running total of every published line can never pass
    /// the event's funding goal, so the budget sponsors see is always one
    /// the event could fully fund. Returns the line ID.
    pub fn add_budget_line(
        env: Env,
        organizer: Address,
        event_id: u32,
        recipient: Address,
        amount: i128,
        purpose: String,
    ) -> Result<u32, Error> {
        organizer.require_auth();

        let event = load_event(&env, event_id)?;
        require_organizer(&event, &organizer)?;
        require_active(&event)?;
        if event.balance > 0 {
            return Err(Error::BudgetLocked);
        }
        if amount <= 0 {
            return Err(Error::InvalidAmount);
        }
        if purpose.is_empty() || purpose.len() > MAX_MEMO_LEN {
            return Err(Error::InvalidMemo);
        }
        let budgeted = load_budgeted_total(&env, event_id);
        if budgeted + amount > event.funding_goal {
            return Err(Error::BudgetExceedsGoal);
        }

        let line_id = load_u32(&env, &DataKey::BudgetLineCount(event_id));
        save(&env, &DataKey::BudgetLineCount(event_id), &(line_id + 1));
        save(
            &env,
            &DataKey::BudgetLine(event_id, line_id),
            &BudgetLine {
                recipient: recipient.clone(),
                amount,
                purpose: purpose.clone(),
                released: 0,
            },
        );
        save(
            &env,
            &DataKey::BudgetedTotal(event_id),
            &(budgeted + amount),
        );

        BudgetLineAdded {
            event_id,
            line_id,
            recipient,
            amount,
            purpose,
        }
        .publish(&env);
        Ok(line_id)
    }

    /// Organizer removes a budget line they published by mistake, freeing
    /// its amount back against the funding goal so a corrected line can
    /// take its place. Allowed under exactly the same conditions as
    /// `add_budget_line` — only while `Active` and before the first
    /// sponsorship or ticket sale — so a line already visible to a sponsor
    /// can never quietly disappear. The line's ID is never reused.
    pub fn remove_budget_line(
        env: Env,
        organizer: Address,
        event_id: u32,
        line_id: u32,
    ) -> Result<(), Error> {
        organizer.require_auth();

        let event = load_event(&env, event_id)?;
        require_organizer(&event, &organizer)?;
        require_active(&event)?;
        if event.balance > 0 {
            return Err(Error::BudgetLocked);
        }

        let key = DataKey::BudgetLine(event_id, line_id);
        let mut line: BudgetLine = env
            .storage()
            .persistent()
            .get(&key)
            .ok_or(Error::BudgetLineNotFound)?;
        if line.amount == 0 {
            return Err(Error::BudgetLineNotFound);
        }

        let budgeted = load_budgeted_total(&env, event_id);
        save(
            &env,
            &DataKey::BudgetedTotal(event_id),
            &(budgeted - line.amount),
        );

        line.amount = 0;
        save(&env, &key, &line);

        BudgetLineRemoved { event_id, line_id }.publish(&env);
        Ok(())
    }

    /// Organizer releases escrowed funds against a published budget line,
    /// after the event has ended. Every release is stored as a public
    /// payout record; the recipient and memo come from the line, and the
    /// release can never push the line's total past its budgeted amount.
    /// Returns the payout ID.
    pub fn release_funds(
        env: Env,
        organizer: Address,
        event_id: u32,
        line_id: u32,
        amount: i128,
    ) -> Result<u32, Error> {
        organizer.require_auth();

        let mut event = load_event(&env, event_id)?;
        require_organizer(&event, &organizer)?;
        if event.status != EventStatus::Ended {
            return Err(Error::EventNotEnded);
        }
        if amount <= 0 {
            return Err(Error::InvalidAmount);
        }
        if amount > event.balance {
            return Err(Error::InsufficientFunds);
        }

        let mut line: BudgetLine = env
            .storage()
            .persistent()
            .get(&DataKey::BudgetLine(event_id, line_id))
            .ok_or(Error::BudgetLineNotFound)?;
        if line.released + amount > line.amount {
            return Err(Error::BudgetLineExceeded);
        }
        line.released += amount;
        save(&env, &DataKey::BudgetLine(event_id, line_id), &line);

        let payout_id = load_u32(&env, &DataKey::PayoutCounter(event_id));
        save(&env, &DataKey::PayoutCounter(event_id), &(payout_id + 1));
        save(
            &env,
            &DataKey::Payout(event_id, payout_id),
            &Payout {
                recipient: line.recipient.clone(),
                amount,
                line_id,
                memo: line.purpose.clone(),
                timestamp: env.ledger().timestamp(),
                receipt_hash: None,
                receipt_uri: None,
            },
        );
        save(
            &env,
            &DataKey::TotalReleased(event_id),
            &(load_total_released(&env, event_id) + amount),
        );
        event.balance -= amount;
        save(&env, &DataKey::Event(event_id), &event);

        let mut stats = load_organizer_stats(&env, &organizer);
        stats.total_released += amount;
        save_organizer_stats(&env, &organizer, &stats);

        pay_out(&env, &line.recipient, amount)?;

        FundsReleased {
            event_id,
            recipient: line.recipient,
            payout_id,
            line_id,
            amount,
            memo: line.purpose,
        }
        .publish(&env);
        Ok(payout_id)
    }

    /// Organizer attaches a receipt hash (and optionally where to find the
    /// document itself) to a payout as proof of spend. Settable only once
    /// per payout — a receipt is evidence, not something to revise later.
    pub fn attach_receipt(
        env: Env,
        organizer: Address,
        event_id: u32,
        payout_id: u32,
        receipt_hash: BytesN<32>,
        receipt_uri: Option<String>,
    ) -> Result<(), Error> {
        organizer.require_auth();

        let event = load_event(&env, event_id)?;
        require_organizer(&event, &organizer)?;
        if let Some(uri) = &receipt_uri {
            if uri.len() > MAX_RECEIPT_URI_LEN {
                return Err(Error::InvalidReceiptUri);
            }
        }

        let key = DataKey::Payout(event_id, payout_id);
        let mut payout: Payout = env
            .storage()
            .persistent()
            .get(&key)
            .ok_or(Error::PayoutNotFound)?;
        if payout.receipt_hash.is_some() {
            return Err(Error::ReceiptAlreadyAttached);
        }

        payout.receipt_hash = Some(receipt_hash.clone());
        payout.receipt_uri = receipt_uri;
        save(&env, &key, &payout);

        ReceiptAttached {
            event_id,
            payout_id,
            receipt_hash,
        }
        .publish(&env);
        Ok(())
    }

    // ─── Queries — readable by anyone ────────────────────────────────────────

    pub fn get_event(env: Env, event_id: u32) -> Result<Event, Error> {
        load_event(&env, event_id)
    }

    pub fn get_tiers(env: Env, event_id: u32) -> Result<Vec<TicketTier>, Error> {
        load_tiers(&env, event_id)
    }

    pub fn get_ticket(env: Env, event_id: u32, ticket_id: u32) -> Result<Ticket, Error> {
        require_event_exists(&env, event_id)?;
        load_ticket(&env, event_id, ticket_id)
    }

    /// Returns up to `limit` (capped at `MAX_OWNER_TICKET_PAGE`) ticket IDs
    /// `owner` has bought or received by transfer, starting at `start`.
    ///
    /// This is a history, not a live "currently owned" list: a ticket appears
    /// here under every address that has ever held it, including one it was
    /// later transferred away from. Check `get_ticket(event_id, id).owner`
    /// against `owner` to find out which of these are still current.
    pub fn get_tickets_by_owner(
        env: Env,
        event_id: u32,
        owner: Address,
        start: u32,
        limit: u32,
    ) -> Result<Vec<u32>, Error> {
        require_event_exists(&env, event_id)?;
        let count = load_u32(&env, &DataKey::OwnerTicketCount(event_id, owner.clone()));
        let end = start
            .saturating_add(limit.min(MAX_OWNER_TICKET_PAGE))
            .min(count);

        let mut out = Vec::new(&env);
        for i in start..end {
            let ticket_id: u32 = env
                .storage()
                .persistent()
                .get(&DataKey::OwnerTicket(event_id, owner.clone(), i))
                .expect("owner ticket index within count must exist");
            out.push_back(ticket_id);
        }
        Ok(out)
    }

    /// Returns how many tickets `owner` has ever bought or received by
    /// transfer for an event (see `get_tickets_by_owner` for what that means).
    pub fn owner_ticket_count(env: Env, event_id: u32, owner: Address) -> Result<u32, Error> {
        require_event_exists(&env, event_id)?;
        Ok(load_u32(&env, &DataKey::OwnerTicketCount(event_id, owner)))
    }

    /// Returns an organizer's on-chain track record. All zeros for an
    /// address that has never organized anything — there's nothing to
    /// distinguish "unknown" from "known but zero" worth erroring over.
    pub fn get_organizer_stats(env: Env, organizer: Address) -> OrganizerStats {
        load_organizer_stats(&env, &organizer)
    }

    /// Returns up to `limit` (capped at `MAX_ORGANIZER_EVENTS_PAGE`) event
    /// IDs `organizer` has ever created, starting at `start`, oldest first.
    pub fn get_organizer_events(env: Env, organizer: Address, start: u32, limit: u32) -> Vec<u32> {
        let count = load_u32(&env, &DataKey::OrganizerEventCount(organizer.clone()));
        let end = start
            .saturating_add(limit.min(MAX_ORGANIZER_EVENTS_PAGE))
            .min(count);

        let mut out = Vec::new(&env);
        for i in start..end {
            let event_id: u32 = env
                .storage()
                .persistent()
                .get(&DataKey::OrganizerEvent(organizer.clone(), i))
                .expect("organizer event index within count must exist");
            out.push_back(event_id);
        }
        out
    }

    /// Returns how much a sponsor currently has contributed (and not yet been
    /// refunded) for an event.
    pub fn get_sponsor_total(env: Env, event_id: u32, sponsor: Address) -> Result<i128, Error> {
        require_event_exists(&env, event_id)?;
        Ok(load_sponsor_total(&env, event_id, &sponsor))
    }

    /// Returns up to `limit` sponsorships (capped at `MAX_SPONSORSHIP_PAGE`)
    /// starting at `start`, ordered by the time they were made. `start` past
    /// the end returns an empty page rather than an error.
    pub fn get_sponsorships(
        env: Env,
        event_id: u32,
        start: u32,
        limit: u32,
    ) -> Result<Vec<Sponsorship>, Error> {
        require_event_exists(&env, event_id)?;
        let count = load_u32(&env, &DataKey::SponsorshipCount(event_id));
        let end = start
            .saturating_add(limit.min(MAX_SPONSORSHIP_PAGE))
            .min(count);

        let mut out = Vec::new(&env);
        for i in start..end {
            let sponsorship: Sponsorship = env
                .storage()
                .persistent()
                .get(&DataKey::Sponsorship(event_id, i))
                .expect("sponsorship index within count must exist");
            out.push_back(sponsorship);
        }
        Ok(out)
    }

    pub fn event_count(env: Env) -> u32 {
        env.storage()
            .instance()
            .get(&DataKey::EventCounter)
            .unwrap_or(0)
    }

    pub fn ticket_count(env: Env, event_id: u32) -> Result<u32, Error> {
        require_event_exists(&env, event_id)?;
        Ok(env
            .storage()
            .persistent()
            .get(&DataKey::TicketCounter(event_id))
            .unwrap_or(0))
    }

    /// Returns the total number of sponsorship contributions for an event.
    pub fn sponsor_count(env: Env, event_id: u32) -> Result<u32, Error> {
        require_event_exists(&env, event_id)?;
        Ok(load_u32(&env, &DataKey::SponsorshipCount(event_id)))
    }

    /// Returns the number of ticket tiers for an event.
    pub fn tier_count(env: Env, event_id: u32) -> Result<u32, Error> {
        Ok(load_tiers(&env, event_id)?.len())
    }

    /// Returns the token contract address configured at deployment.
    pub fn get_token(env: Env) -> Result<Address, Error> {
        load_token(&env)
    }

    pub fn get_balance(env: Env, event_id: u32) -> Result<i128, Error> {
        Ok(load_event(&env, event_id)?.balance)
    }

    /// Returns how much of an event's funding goal is still unfunded
    /// (`funding_goal - balance`), saturating at zero — once the goal is
    /// reached there is nothing left to raise. Saves clients from computing
    /// this themselves from two separate reads.
    pub fn get_remaining_funding_goal(env: Env, event_id: u32) -> Result<i128, Error> {
        let event = load_event(&env, event_id)?;
        Ok((event.funding_goal - event.balance).max(0))
    }

    pub fn get_organizer(env: Env, event_id: u32) -> Result<Address, Error> {
        Ok(load_event(&env, event_id)?.organizer)
    }

    pub fn get_payout(env: Env, event_id: u32, payout_id: u32) -> Result<Payout, Error> {
        require_event_exists(&env, event_id)?;
        env.storage()
            .persistent()
            .get(&DataKey::Payout(event_id, payout_id))
            .ok_or(Error::PayoutNotFound)
    }

    /// Returns the number of payouts released for an event.
    pub fn payout_count(env: Env, event_id: u32) -> Result<u32, Error> {
        require_event_exists(&env, event_id)?;
        Ok(load_u32(&env, &DataKey::PayoutCounter(event_id)))
    }

    /// A removed line (see `remove_budget_line`) still returns `Ok` here,
    /// zeroed rather than gone — its ID is never reused — so `amount == 0`
    /// is how a caller tells a removed line from a live one.
    pub fn get_budget_line(env: Env, event_id: u32, line_id: u32) -> Result<BudgetLine, Error> {
        require_event_exists(&env, event_id)?;
        env.storage()
            .persistent()
            .get(&DataKey::BudgetLine(event_id, line_id))
            .ok_or(Error::BudgetLineNotFound)
    }

    /// Returns how much of a budget line remains unreleased (`amount - released`).
    pub fn get_budget_line_remaining(env: Env, event_id: u32, line_id: u32) -> Result<i128, Error> {
        let line = Self::get_budget_line(env, event_id, line_id)?;
        Ok(line.amount - line.released)
    }

    /// Returns the number of budget lines published for an event.
    pub fn budget_line_count(env: Env, event_id: u32) -> Result<u32, Error> {
        require_event_exists(&env, event_id)?;
        Ok(load_u32(&env, &DataKey::BudgetLineCount(event_id)))
    }

    /// Returns the total USDC released from an event's escrow. Together with
    /// `get_balance`, this shows how much was raised and how much was spent.
    pub fn total_released(env: Env, event_id: u32) -> Result<i128, Error> {
        require_event_exists(&env, event_id)?;
        Ok(load_total_released(&env, event_id))
    }
}

#[cfg(test)]
mod test;

#[cfg(test)]
mod property_tests;
