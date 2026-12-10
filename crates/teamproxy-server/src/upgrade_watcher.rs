//! Graceful drain-and-restart after a binary update (v2.0.21): a running server notices the
//! swapped binary, waits until it is idle, drains and hands over to the new binary.
//!
//! Contract (group lead): module owned by the drain-restart lane.
