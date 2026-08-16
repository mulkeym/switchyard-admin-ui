// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Typed failures surfaced by libsy's orchestration APIs.

use std::error::Error as StdError;

use switchyard_protocol::{LlmClientError, ModelId, RoutingFallbackReason};
use thiserror::Error;

/// Result type returned by libsy APIs.
pub type Result<T> = std::result::Result<T, LibsyError>;

/// Failures surfaced while selecting a route, driving an algorithm, or serving a model call.
#[derive(Debug, Error)]
pub enum LibsyError {
    /// A named target was not present in the configured target set.
    #[error("target {target:?} was not found")]
    TargetNotFound {
        /// Missing target model id.
        target: ModelId,
    },

    /// Routing was attempted without any configured targets.
    #[error("no routing targets are configured")]
    NoTargets,

    /// An algorithm could not complete for an algorithm-specific reason.
    #[error("{message}")]
    AlgorithmError {
        /// Description of the algorithm failure.
        message: String,
    },

    /// The step-stream driver could not complete an operation.
    #[error(transparent)]
    Driver(#[from] DriverError),

    /// An algorithm's step stream ended without a terminal response.
    #[error("algorithm run ended without a final response")]
    MissingFinalResponse,

    /// A target's protocol client failed while serving a routed request.
    #[error("client call to target {target:?} failed: {source}")]
    ClientCall {
        /// Target whose client failed.
        target: ModelId,
        /// Typed error supplied by the protocol-owned client trait.
        #[source]
        source: LlmClientError,
    },

    /// Every target overflowed its context window.
    #[error("every target exceeded its context window")]
    AllTargetsExcluded,

    /// A user extension or other foreign operation failed.
    #[error("{operation} failed: {source}")]
    External {
        /// Short description of the operation that failed.
        operation: &'static str,
        /// Original failure.
        #[source]
        source: Box<dyn StdError + Send + Sync>,
    },
}

impl LibsyError {
    /// Wrap an error returned by the protocol-owned client trait.
    pub fn client_call(target: impl Into<ModelId>, source: LlmClientError) -> Self {
        Self::ClientCall {
            target: target.into(),
            source,
        }
    }

    /// Why a route may replace this failure's target, when the error is a
    /// context overflow or an unavailable upstream.
    pub fn routing_fallback_reason(&self) -> Option<RoutingFallbackReason> {
        let Self::ClientCall { source, .. } = self else {
            return None;
        };
        match source {
            LlmClientError::ContextWindowExceeded { .. } => {
                Some(RoutingFallbackReason::ContextWindow)
            }
            LlmClientError::Transport { .. } | LlmClientError::Timeout { .. } => {
                Some(RoutingFallbackReason::Unavailable)
            }
            LlmClientError::UpstreamHttp { status, .. }
                if matches!(*status, 403 | 408 | 429) || (500..=599).contains(status) =>
            {
                Some(RoutingFallbackReason::Unavailable)
            }
            _ => None,
        }
    }

    /// Preserve a concrete foreign error with a description of the failed operation.
    pub fn external(
        operation: &'static str,
        source: impl StdError + Send + Sync + 'static,
    ) -> Self {
        Self::External {
            operation,
            source: Box::new(source),
        }
    }
}

/// Failures in the step-stream driver.
#[derive(Debug, Error)]
pub enum DriverError {
    /// The consumer side of the step channel was dropped.
    #[error("driver stream is closed")]
    StreamClosed,

    /// One side of a response promise was dropped before delivery.
    #[error("driver response promise was dropped")]
    ResponseDropped,

    /// The consumer took the call's contents with `CallModel::into_parts` instead of
    /// answering it, so the run ends here by the consumer's choice. Distinct from
    /// [`ResponseDropped`](Self::ResponseDropped), which means the promise was lost.
    #[error("model call was abandoned by the consumer")]
    Abandoned,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn client_call_preserves_target_and_source() {
        let error = LibsyError::client_call(
            "strong",
            LlmClientError::General("upstream down".to_string()),
        );
        match &error {
            LibsyError::ClientCall { target, source } => {
                assert_eq!(target, "strong");
                assert_eq!(source.to_string(), "upstream down");
            }
            other => panic!("expected ClientCall, got {other:?}"),
        }
        assert_eq!(
            StdError::source(&error).map(ToString::to_string),
            Some("upstream down".to_string())
        );
    }

    #[test]
    fn external_preserves_operation_and_source() {
        let error = LibsyError::external(
            "loading extension",
            std::io::Error::other("bad configuration"),
        );
        assert!(matches!(
            &error,
            LibsyError::External { operation, .. } if *operation == "loading extension"
        ));
        assert_eq!(
            StdError::source(&error).map(ToString::to_string),
            Some("bad configuration".to_string())
        );
    }

    #[test]
    fn routing_fallback_reason_matches_context_and_unavailable_only() {
        assert_eq!(
            LibsyError::client_call(
                "target",
                LlmClientError::ContextWindowExceeded {
                    model: ModelId::from("target"),
                    message: "too long".to_string(),
                },
            )
            .routing_fallback_reason(),
            Some(RoutingFallbackReason::ContextWindow)
        );
        assert_eq!(
            LibsyError::client_call(
                "target",
                LlmClientError::UpstreamHttp {
                    status: 503,
                    body: "busy".to_string(),
                },
            )
            .routing_fallback_reason(),
            Some(RoutingFallbackReason::Unavailable)
        );
        assert_eq!(
            LibsyError::client_call(
                "target",
                LlmClientError::UpstreamHttp {
                    status: 400,
                    body: "bad request".to_string(),
                },
            )
            .routing_fallback_reason(),
            None
        );
    }
}
