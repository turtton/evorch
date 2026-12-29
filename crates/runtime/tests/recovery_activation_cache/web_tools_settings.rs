//! A restart where the Agent web tools switch (`sandbox.web_tools_enabled`) changed (#2021).
//!
//! As with `run_js` (`run_js_settings`), a run that already sent a request keeps the tool list it
//! sent: the switch only decides whether its web calls run. So neither restart is a tool boundary,
//! the successor sends the predecessor's tools and history, and the cache prefix is reused.
use super::Wire;
use super::run_js_settings::{Case, Setting, cold, planned};

const CASES: [Case; 2] = [
    Case {
        label: "web tools on to off",
        before: Setting::WebTools(true),
        after: Setting::WebTools(false),
        offered: true,
    },
    Case {
        label: "web tools off to on",
        before: Setting::WebTools(false),
        after: Setting::WebTools(true),
        offered: false,
    },
];

#[tokio::test]
async fn a_planned_restart_keeps_the_tools_a_run_sent_whatever_web_tools_say_now() {
    for wire in [Wire::ChatCompletions, Wire::Responses] {
        for case in &CASES {
            planned(wire, case).await;
        }
    }
}

#[tokio::test]
async fn a_cold_restart_keeps_the_tools_a_run_sent_whatever_web_tools_say_now() {
    for wire in [Wire::ChatCompletions, Wire::Responses] {
        for case in &CASES {
            cold(wire, case).await;
        }
    }
}
