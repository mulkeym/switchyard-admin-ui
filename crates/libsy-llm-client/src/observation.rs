// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Request-scoped observations emitted while serving an algorithm run.

use std::sync::Arc;
use std::time::Duration;

use switchyard_libsy::LibsyError;
use switchyard_protocol::{ModelId, RoutingFallbackReason, Usage};

/// Why an observed model call failed.
///
/// Recoverable kinds match [`LibsyError::routing_fallback_reason`]: the router
/// may try another target. `Other` is a hard failure.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CallFailure {
    /// The upstream rejected the prompt as too large for this model.
    ContextWindow,
    /// The upstream was unreachable, timed out, or returned 403/408/429/5xx.
    Unavailable,
    /// Any other client or algorithm failure.
    Other,
}

impl CallFailure {
    /// Classifies a completed call's error the same way route fallback does.
    pub fn from_libsy_error(error: &LibsyError) -> Self {
        match error.routing_fallback_reason() {
            Some(RoutingFallbackReason::ContextWindow) => Self::ContextWindow,
            Some(RoutingFallbackReason::Unavailable) => Self::Unavailable,
            None => Self::Other,
        }
    }

    /// Whether the router may replace this target and continue the request.
    pub const fn is_recoverable(self) -> bool {
        matches!(self, Self::ContextWindow | Self::Unavailable)
    }
}

/// One completed model call observed at the algorithm offload boundary.
#[derive(Clone, Debug)]
pub struct LlmCallObservation {
    /// Model selected for the completed call.
    pub selected_model: ModelId,
    /// Whether this call generated an answer rather than a routing verdict.
    pub is_answer_call: bool,
    /// Whether the call completed successfully.
    pub is_success: bool,
    /// Failure kind when `is_success` is false. `None` on success.
    pub failure: Option<CallFailure>,
    /// Time spent waiting for the model call to resolve.
    pub duration: Duration,
    /// Normalized usage for a buffered successful response.
    pub usage: Option<Usage>,
    /// Buffered assistant text for a judge or classifier reply.
    ///
    /// Answer calls leave this empty so the served completion is not copied into
    /// a routing observation.
    pub response: String,
}

/// One request-scoped observation emitted by the algorithm runner.
#[derive(Clone, Debug)]
pub enum RunObservation {
    /// A completed model call.
    LlmCall(LlmCallObservation),
    /// Routing time recorded by the `switchyard.routing_overhead_ms` metric.
    RoutingOverhead(Duration),
}

/// Request-scoped callback for algorithm-run observations.
///
/// The runner invokes this callback inline while resolving observations. Several
/// runs may invoke the same observer concurrently, so implementations must be
/// thread-safe, fast, and non-blocking.
pub type RunObserver = Arc<dyn Fn(RunObservation) + Send + Sync>;
