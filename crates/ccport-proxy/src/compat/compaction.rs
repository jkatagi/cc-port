#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContextBudget {
    pub context_window: u64,
    pub max_output_tokens: u64,
    pub reserve_tokens: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContextOverflow {
    pub estimated_input_tokens: u64,
    pub context_window: u64,
    pub max_output_tokens: u64,
    pub reserve_tokens: u64,
    pub available_input_tokens: u64,
}

impl ContextOverflow {
    /// Fixed recovery sentinel for retries after compaction.
    pub const RECOVERY_SENTINEL: &'static str = "ccport:context-overflow:compact-and-retry";
}

/// Checks the adapted request's estimated input against the target model's context window.
pub fn preflight_adapted_request(
    estimated_input_tokens: u64,
    budget: ContextBudget,
) -> Result<(), ContextOverflow> {
    let reserved = budget
        .max_output_tokens
        .saturating_add(budget.reserve_tokens);
    let available_input_tokens = budget.context_window.saturating_sub(reserved);
    if estimated_input_tokens > available_input_tokens {
        return Err(ContextOverflow {
            estimated_input_tokens,
            context_window: budget.context_window,
            max_output_tokens: budget.max_output_tokens,
            reserve_tokens: budget.reserve_tokens,
            available_input_tokens,
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn context_preflight_accounts_for_output_and_reserve() {
        let budget = ContextBudget {
            context_window: 100,
            max_output_tokens: 20,
            reserve_tokens: 5,
        };
        assert!(preflight_adapted_request(75, budget).is_ok());
        let overflow = preflight_adapted_request(76, budget).unwrap_err();
        assert_eq!(overflow.available_input_tokens, 75);
        assert_eq!(overflow.max_output_tokens, 20);
        assert_eq!(overflow.reserve_tokens, 5);
        assert_eq!(
            ContextOverflow::RECOVERY_SENTINEL,
            "ccport:context-overflow:compact-and-retry"
        );
    }
}
