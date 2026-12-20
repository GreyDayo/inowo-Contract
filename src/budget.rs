use soroban_sdk::Env;

use crate::DataKey;

pub(crate) fn load_budgeted_total(env: &Env, event_id: u32) -> i128 {
    env.storage()
        .persistent()
        .get(&DataKey::BudgetedTotal(event_id))
        .unwrap_or(0)
}
