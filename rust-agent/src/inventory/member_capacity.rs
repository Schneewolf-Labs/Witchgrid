//! Pure private-fixture interpretation of the v0.9.7 sharing member helpers.

/// Typed `intent` object with signed i32 fields. None represents a missing or
/// null field. An absent/null profile or intent is supplied as None to the
/// helpers. Other dynamic types and conversions into i32 are unqualified.
#[derive(Debug, Default)]
pub struct MemberIntent {
    pub parallel_slots: Option<i32>,
    pub context: Option<i32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemberCapacityError {
    MissingParallelSlots,
    InvalidParallelSlots,
    MissingContext,
    AdditionOverflow,
}

impl std::fmt::Display for MemberCapacityError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::MissingParallelSlots => "sharing profile needs intent.parallel_slots",
            Self::InvalidParallelSlots => "intent.parallel_slots must be >= 1",
            Self::MissingContext => "sharing profile needs intent.context",
            Self::AdditionOverflow => "Integer overflow: i32 addition",
        })
    }
}

pub fn member_slots(intent: Option<&MemberIntent>) -> Result<i32, MemberCapacityError> {
    let slots = intent
        .and_then(|intent| intent.parallel_slots)
        .ok_or(MemberCapacityError::MissingParallelSlots)?;
    if slots < 1 {
        return Err(MemberCapacityError::InvalidParallelSlots);
    }
    Ok(slots)
}

pub fn member_ctx_per_slot(intent: Option<&MemberIntent>) -> Result<i32, MemberCapacityError> {
    let context = intent
        .and_then(|intent| intent.context)
        .ok_or(MemberCapacityError::MissingContext)?;
    let slots = member_slots(intent)?;
    // The pinned source checks the addition before subtracting one. Since
    // slots >= 1, a successful sum is >= i32::MIN + 1; subtraction and division
    // cannot overflow. Integer division truncates toward zero even for negatives.
    let sum = context
        .checked_add(slots)
        .ok_or(MemberCapacityError::AdditionOverflow)?;
    Ok((sum - 1) / slots)
}
