//! Application-layer remote enrollment service: operator operations,
//! coordinator protocol handling, admission gate and cleanup.

pub mod service;

pub use service::{
    EnrollmentOperator, EnrollmentService, EnrollmentStatusView, IssuedEnrollmentToken,
    TokenIssueParams,
};
