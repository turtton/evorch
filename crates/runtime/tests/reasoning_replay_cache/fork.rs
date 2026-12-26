//! A fork is an independent request: it is sent the source's completed turns under the ordinary
//! send rule for the model that answers it, and the source's record is never touched.
use super::*;

fn reasoning_blocks(messages: &[providers::Message]) -> Vec<Value> {
    messages
        .iter()
        .flat_map(|message| &message.content)
        .filter(|block| matches!(block, providers::ContentBlock::Reasoning { .. }))
        .map(|block| serde_json::to_value(block).unwrap())
        .collect()
}

// E8. Given: a DeepSeek chat that ended after a tool loop and a final answer
// When: it is forked at its completed turn, (i) on the same model, (ii) on Kimi whose entry is
// set to `omit`
// Then: (i) the fork's first request is the source's last sent request, plus the source's final
// answer with its reasoning, plus the fork's message; (ii) Kimi is sent what DeepSeek generated
// (it follows the legacy rule for the destination) but not what it generates itself. Either
// way the source's record is unchanged, the fork inherits the saved reasoning with its
// markers, and the fork's next request reuses the first one from the cache.
#[tokio::test]
async fn a_fork_is_sent_the_source_history_under_the_ordinary_send_rule() {
    for kimi in [false, true] {
        let next = if kimi { KIMI } else { DS };
        let mock = StreamingMockOpenAi::spawn_with_prompt_cache_models(
            vec![
                calls(DS, "s1", "R1", &[("call-1", 3)]),
                answer(DS, "s2", "R2", "first answer"),
                calls(next, "f1", "R3", &[("call-2", 4)]),
                answer(next, "f2", "R4", "fork answer"),
            ],
            vec![DS.into(), KIMI.into()],
        );
        let config = Rig::config(
            &[
                Prov::new("ds", DS, None, &mock),
                Prov::new("k", KIMI, Some("omit"), &mock),
            ],
            &["ds"],
        );
        let mut rig = Rig::new(&config);
        let source = rig
            .runtime
            .delegate_chat("source", Role::Worker, "goal".into(), interactive())
            .unwrap();
        let mut events = rig.until_waiting(source).await;
        let mut boundary = events.iter().find_map(|event| match &event.kind {
            EventKind::Lifecycle(LifecycleEvent::TurnCompleted {
                run_id,
                context_len,
            }) if run_id == &source.to_string() => Some(*context_len),
            _ => None,
        });
        while boundary.is_none() {
            let event = rig.events.recv().await.unwrap();
            if let EventKind::Lifecycle(LifecycleEvent::TurnCompleted {
                run_id,
                context_len,
            }) = &event.kind
                && run_id == &source.to_string()
            {
                boundary = Some(*context_len);
            }
            events.push(event);
        }
        let before = rig.saved_messages(source);

        let mut fork_config = interactive();
        if kimi {
            fork_config.model_preference = Some(preference("k", KIMI));
        }
        let fork = rig
            .runtime
            .delegate_chat_seeded(
                "fork",
                Role::Worker,
                "fork message".into(),
                fork_config,
                Some(runtime::ChatForkSeed {
                    source_run_id: source.to_string(),
                    context_len: boundary.unwrap(),
                }),
            )
            .unwrap();
        let fork_events = rig.until_waiting(fork).await;
        rig.runtime.cancel(fork).unwrap();
        rig.runtime.wait(fork).await.unwrap();
        rig.runtime.cancel(source).unwrap();
        rig.runtime.wait(source).await.unwrap();

        let requests = chat_requests_of(&mock);
        assert_eq!(requests.len(), 4, "kimi={kimi}");
        let mut expected: Vec<Value> = requests[1]["messages"].as_array().unwrap().clone();
        expected.push(
            json!({"role": "assistant", "content": "first answer", "reasoning_content": "R2"}),
        );
        expected.push(json!({"role": "user", "content": "fork message"}));
        let first = requests[2]["messages"].as_array().unwrap();
        assert_eq!(thoughts(&requests[2]), some(&["R1", "R2"]), "kimi={kimi}");
        assert_append_only(CacheProtocol::OpenAi, &requests[2], &requests[3]).unwrap();
        let completed = completed(&fork_events);
        assert!(completed[1].1 >= completed[0].0, "{completed:?}");
        if kimi {
            assert_eq!(requests[2]["model"], KIMI);
            // Only the System message may be rebuilt for the other model.
            assert_eq!(first[1..], expected[1..]);
            // Kimi's own reasoning follows its `omit`.
            assert_eq!(
                thoughts(&requests[3]),
                vec![Some("R1".to_string()), Some("R2".to_string()), None]
            );
        } else {
            assert_eq!(*first, expected);
            assert_eq!(
                thoughts(&requests[3]),
                some(&["R1", "R2", "R3"]),
                "DeepSeek's own reasoning is sent back"
            );
        }
        support::assert_no_unexpected_input(&events);
        let after = rig.saved_messages(source);
        assert_eq!(
            serde_json::to_value(&after[..before.len()]).unwrap(),
            serde_json::to_value(&before).unwrap(),
            "the source's saved history is not rewritten"
        );
        let inherited = reasoning_blocks(&rig.saved_messages(fork));
        let source_blocks = reasoning_blocks(&before);
        assert_eq!(
            inherited[..source_blocks.len()],
            source_blocks[..],
            "the fork inherits the saved reasoning with its markers"
        );
    }
}
