// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use cargo_aprz_lib::internals::facts::BugLabelMatcher;
use cargo_aprz_lib::internals::facts::hosting::hosting_data_from_payload_at;
use cargo_aprz_protocol::{HostingIssuePayload, HostingPayload, HostingPullRequestPayload};
use jiff::Timestamp;

#[test]
fn protocol_adapter_preserves_reopened_issue_and_pull_request_aggregation() {
    let now = Timestamp::from_second(1_700_000_000).expect("fixed timestamp is valid");
    let day = 24 * 60 * 60;
    let payload = HostingPayload {
        collected_at: now.as_second(),
        stars: 7,
        forks: 2,
        subscribers: 3,
        label_table: vec!["C-bug".to_string(), "enhancement".to_string()],
        issues: vec![HostingIssuePayload {
            c: now.as_second() - 2 * day,
            x: Some(now.as_second() - day),
            o: true,
            l: vec![0, 1],
        }],
        pull_requests: vec![HostingPullRequestPayload {
            c: now.as_second() - 3 * day,
            x: Some(now.as_second() - 2 * day),
            m: Some(now.as_second() - 2 * day),
            o: false,
        }],
    };
    let matcher = BugLabelMatcher::new(&["bug".to_string()]).expect("bug pattern is valid");

    let data = hosting_data_from_payload_at(&payload, &matcher, now).expect("payload timestamps and labels are valid");

    assert_eq!(data.stars, 7);
    assert_eq!(data.forks, 2);
    assert_eq!(data.subscribers, 3);
    assert_eq!(data.open_issues, 1);
    assert_eq!(data.open_bugs, 1);
    assert_eq!(data.issues_closed.total, 1);
    assert_eq!(data.bugs_closed.total, 1);
    assert_eq!(data.closed_issue_age.avg, 0);
    assert_eq!(data.closed_bug_age.avg, 0);
    assert_eq!(data.open_issue_age.avg, 2);
    assert_eq!(data.labeled_issue_ratio, 100);
    assert_eq!(data.open_prs, 0);
    assert_eq!(data.prs_merged.total, 1);
    assert_eq!(data.merged_pr_age.avg, 1);
}

#[test]
fn protocol_adapter_rejects_unknown_label_indexes_without_partial_conversion() {
    let payload = HostingPayload {
        collected_at: 0,
        stars: 0,
        forks: 0,
        subscribers: 0,
        label_table: Vec::new(),
        issues: vec![HostingIssuePayload {
            c: 0,
            x: None,
            o: true,
            l: vec![0],
        }],
        pull_requests: Vec::new(),
    };
    let matcher = BugLabelMatcher::default();

    let error = hosting_data_from_payload_at(&payload, &matcher, Timestamp::from_second(1).expect("fixed timestamp is valid"))
        .expect_err("unknown label indexes cannot be mapped losslessly");

    assert!(error.to_string().contains("out of range"));
}
