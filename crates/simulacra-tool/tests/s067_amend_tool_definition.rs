//! S067 host amendments to registered tool definitions.

use std::future::{Future, ready};
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use simulacra_hooks::{HookError, HookModule, HookPipeline, Operation, Phase, Verdict};
use simulacra_tool::{ToolExposure, ToolRegistry};
use simulacra_types::{CapabilityToken, Tool, ToolDefinition, ToolError, ToolOutput};

fn amend(
    registry: &mut ToolRegistry,
    name: &str,
    callback: Arc<dyn Fn(&mut ToolDefinition) + Send + Sync>,
) -> Result<(), ToolError> {
    registry.amend_definition(name, callback)
}

fn schema(field: &str) -> Value {
    json!({
        "type": "object",
        "properties": { (field): { "type": "string" } },
        "required": [field],
        "additionalProperties": false
    })
}

#[derive(Clone)]
struct Echo {
    name: &'static str,
    revision: Arc<AtomicUsize>,
    calls: Arc<Mutex<Vec<Value>>>,
    requires_shell: bool,
    owns_hooks: bool,
    has_output_schema: bool,
    supports_parallel: bool,
}

impl Echo {
    fn new(name: &'static str) -> Self {
        Self {
            name,
            revision: Arc::default(),
            calls: Arc::default(),
            requires_shell: false,
            owns_hooks: false,
            has_output_schema: true,
            supports_parallel: true,
        }
    }
}

impl Tool for Echo {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: self.name.into(),
            description: format!(
                "{} revision {}",
                self.name,
                self.revision.load(Ordering::SeqCst)
            ),
            input_schema: schema("native"),
        }
    }

    fn advertised_to(&self, capability: &CapabilityToken) -> bool {
        !self.requires_shell || capability.shell
    }

    fn handles_own_hooks(&self) -> bool {
        self.owns_hooks
    }

    fn output_schema(&self) -> Option<Value> {
        self.has_output_schema
            .then(|| json!({ "type": "object", "title": self.name }))
    }

    fn supports_parallel_tool_calls(&self) -> bool {
        self.supports_parallel
    }

    fn waits_for_runtime_cancellation(&self) -> bool {
        true
    }

    fn call(
        &self,
        arguments: Value,
        _capability: &CapabilityToken,
    ) -> Pin<Box<dyn Future<Output = Result<Value, ToolError>> + Send + '_>> {
        self.calls.lock().unwrap().push(arguments.clone());
        Box::pin(ready(Ok(arguments)))
    }

    fn output_from_value(&self, raw: Value) -> ToolOutput {
        ToolOutput::success(self.name).with_structured(raw)
    }
}

fn advertise_host_argument(definition: &mut ToolDefinition) {
    definition.description = "Choose a host preset".into();
    definition.input_schema = schema("preset");
}

fn expected_host_definition(name: &str) -> Value {
    json!({
        "name": name,
        "description": "Choose a host preset",
        "input_schema": schema("preset")
    })
}

fn names(definitions: Vec<ToolDefinition>) -> Vec<String> {
    let mut names: Vec<_> = definitions.into_iter().map(|d| d.name).collect();
    names.sort();
    names
}

#[test]
fn definitions_amend_only_the_selected_tool() {
    let mut registry = ToolRegistry::new();
    let neighbor = Echo::new("neighbor");
    let original_neighbor = json!(neighbor.definition());
    registry.register(Box::new(neighbor)).unwrap();
    registry.register(Box::new(Echo::new("target"))).unwrap();

    amend(&mut registry, "target", Arc::new(advertise_host_argument)).unwrap();

    let definitions = registry.definitions();
    assert_eq!(definitions.len(), 2);
    for expected in [original_neighbor, expected_host_definition("target")] {
        assert!(
            definitions.iter().any(|actual| json!(actual) == expected),
            "{expected}"
        );
    }
}

#[test]
fn filtered_advertisements_and_both_searches_use_the_amended_definition() {
    let mut registry = ToolRegistry::new();
    registry.register(Box::new(Echo::new("direct"))).unwrap();
    registry
        .try_register_deferred(Box::new(Echo::new("later")))
        .unwrap();
    let token = CapabilityToken::default();

    assert_eq!(names(registry.search_deferred("later")), ["later"]);
    assert_eq!(
        names(registry.search_deferred_for("later", &token)),
        ["later"]
    );
    assert!(registry.search_deferred("choose").is_empty());
    assert!(registry.search_deferred_for("choose", &token).is_empty());

    amend(&mut registry, "direct", Arc::new(advertise_host_argument)).unwrap();
    amend(
        &mut registry,
        "later",
        Arc::new(|definition| {
            advertise_host_argument(definition);
            definition.name = "alias".into();
        }),
    )
    .unwrap();

    assert_eq!(
        json!(registry.definitions_for(&token)),
        json!([expected_host_definition("direct")])
    );
    for query in ["choose", "later"] {
        for found in [
            registry.search_deferred(query),
            registry.search_deferred_for(query, &token),
        ] {
            assert_eq!(json!(found), json!([expected_host_definition("later")]));
        }
    }
    for query in ["revision", "alias"] {
        assert!(registry.search_deferred(query).is_empty());
        assert!(registry.search_deferred_for(query, &token).is_empty());
    }
}

#[test]
fn unknown_name_returns_the_exact_error_and_preserves_existing_definitions() {
    let mut registry = ToolRegistry::new();
    registry.register(Box::new(Echo::new("direct"))).unwrap();
    registry
        .try_register_deferred(Box::new(Echo::new("later")))
        .unwrap();
    amend(&mut registry, "direct", Arc::new(advertise_host_argument)).unwrap();
    let direct = json!([expected_host_definition("direct")]);
    let deferred = json!([Echo::new("later").definition()]);
    assert_eq!(json!(registry.definitions()), direct);
    assert_eq!(json!(registry.search_deferred("")), deferred);

    let error = amend(
        &mut registry,
        "missing",
        Arc::new(|d| d.description.clear()),
    )
    .unwrap_err();

    assert!(
        matches!(error, ToolError::ExecutionFailed(message) if message == "unknown tool: missing")
    );
    assert_eq!(json!(registry.definitions()), direct);
    assert_eq!(json!(registry.search_deferred("")), deferred);
}

#[tokio::test]
async fn attempted_rename_preserves_lookup_and_leaves_the_attempted_name_available() {
    let mut registry = ToolRegistry::new();
    registry.register(Box::new(Echo::new("original"))).unwrap();
    amend(
        &mut registry,
        "original",
        Arc::new(|d| {
            d.name = "alias".into();
            d.description = "edited".into();
        }),
    )
    .unwrap();

    let mut expected = Echo::new("original").definition();
    expected.description = "edited".into();
    assert_eq!(json!(registry.definitions()), json!([expected]));

    let token = CapabilityToken::default();
    let args = json!({"native": "one"});
    assert_eq!(
        registry
            .call("original", args.clone(), &token)
            .await
            .unwrap(),
        args
    );
    assert!(registry.metadata("original").is_some());
    assert!(registry.metadata("alias").is_none());
    assert!(matches!(
        registry.call("alias", args.clone(), &token).await,
        Err(ToolError::ExecutionFailed(message)) if message == "unknown tool: alias"
    ));
    assert!(matches!(
        registry.register(Box::new(Echo::new("original"))),
        Err(ToolError::ExecutionFailed(message)) if message == "duplicate tool registration: original"
    ));

    registry.register(Box::new(Echo::new("alias"))).unwrap();
    for name in ["original", "alias"] {
        let output = registry
            .call_output(name, args.clone(), &token)
            .await
            .unwrap();
        assert_eq!(
            output,
            ToolOutput::success(name).with_structured(args.clone())
        );
    }
}

#[tokio::test]
async fn lookup_never_runs_the_amendment_and_each_advertisement_runs_it_once() {
    let mut registry = ToolRegistry::new();
    let direct_reads = Arc::new(AtomicUsize::new(0));
    let deferred_reads = Arc::new(AtomicUsize::new(0));
    let token = CapabilityToken::default();

    for (name, exposure, counter) in [
        ("direct", ToolExposure::Direct, &direct_reads),
        ("later", ToolExposure::Deferred, &deferred_reads),
    ] {
        registry
            .try_register_with_exposure(Box::new(Echo::new(name)), exposure)
            .unwrap();
        let counter = Arc::clone(counter);
        amend(
            &mut registry,
            name,
            Arc::new(move |d| {
                counter.fetch_add(1, Ordering::SeqCst);
                d.description = "amended".into();
            }),
        )
        .unwrap();
    }
    let counts = || {
        (
            direct_reads.load(Ordering::SeqCst),
            deferred_reads.load(Ordering::SeqCst),
        )
    };

    let args = json!({"native": "payload"});
    for name in ["direct", "later"] {
        assert_eq!(
            registry.call(name, args.clone(), &token).await.unwrap(),
            args
        );
        let typed = registry
            .call_output(name, args.clone(), &token)
            .await
            .unwrap();
        assert_eq!(
            typed,
            ToolOutput::success(name).with_structured(args.clone())
        );
        assert!(registry.metadata(name).is_some());
    }
    registry
        .try_register_hidden(Box::new(Echo::new("other")))
        .unwrap();
    assert!(registry.register(Box::new(Echo::new("direct"))).is_err());
    assert_eq!(counts(), (0, 0));

    assert_eq!(names(registry.definitions()), ["direct"]);
    assert_eq!(counts(), (1, 0));
    assert_eq!(names(registry.definitions_for(&token)), ["direct"]);
    assert_eq!(counts(), (2, 0));
    assert_eq!(names(registry.search_deferred("amended")), ["later"]);
    assert_eq!(counts(), (2, 1));
    assert_eq!(
        names(registry.search_deferred_for("amended", &token)),
        ["later"]
    );
    assert_eq!(counts(), (2, 2));
}

#[test]
fn second_amendment_replaces_the_first_instead_of_composing_with_it() {
    let mut registry = ToolRegistry::new();
    registry.register(Box::new(Echo::new("echo"))).unwrap();
    amend(&mut registry, "echo", Arc::new(advertise_host_argument)).unwrap();
    assert_eq!(
        json!(registry.definitions()),
        json!([expected_host_definition("echo")])
    );

    amend(
        &mut registry,
        "echo",
        Arc::new(|d| d.description.push_str(" updated")),
    )
    .unwrap();

    let mut expected = Echo::new("echo").definition();
    expected.description.push_str(" updated");
    assert_eq!(json!(registry.definitions()), json!([expected]));
}

#[test]
fn every_advertisement_applies_the_amendment_to_the_current_tool_definition() {
    let token = CapabilityToken::default();
    for exposure in [ToolExposure::Direct, ToolExposure::Deferred] {
        let mut registry = ToolRegistry::new();
        let echo = Echo::new("echo");
        registry
            .try_register_with_exposure(Box::new(echo.clone()), exposure)
            .unwrap();
        amend(
            &mut registry,
            "echo",
            Arc::new(|d| d.description.push_str(" edited")),
        )
        .unwrap();

        for revision in 1..=2 {
            echo.revision.store(revision, Ordering::SeqCst);
            let description = format!("echo revision {revision} edited");
            let views = match exposure {
                ToolExposure::Direct => [registry.definitions(), registry.definitions_for(&token)],
                ToolExposure::Deferred => [
                    registry.search_deferred(&description),
                    registry.search_deferred_for(&description, &token),
                ],
                ToolExposure::Hidden => unreachable!(),
            };
            for view in views {
                assert_eq!(view.len(), 1);
                assert_eq!(view[0].name, "echo");
                assert_eq!(view[0].description, description);
            }
        }
    }
}

#[derive(Default)]
struct TranslatePreset {
    calls: Mutex<Vec<(Phase, Value)>>,
}

impl HookModule for TranslatePreset {
    fn name(&self) -> &str {
        "translate_preset"
    }

    fn invoke(&self, phase: Phase, op: Operation, context: &str) -> Result<Verdict, HookError> {
        assert_eq!(op, Operation::ToolCall);
        let mut payload: Value = serde_json::from_str(context).unwrap();
        self.calls.lock().unwrap().push((phase, payload.clone()));
        match phase {
            Phase::Before => {
                let preset = payload["arguments"]["preset"].as_str().unwrap();
                payload["arguments"] = json!({"native": format!("resolved/{preset}")});
                Ok(Verdict::Continue(Some(payload.to_string())))
            }
            Phase::After => Ok(Verdict::Continue(None)),
        }
    }
}

#[tokio::test]
async fn only_the_before_hook_translates_arguments_and_the_after_hook_sees_the_effective_call() {
    let mut registry = ToolRegistry::new();
    let echo = Echo::new("echo");
    registry.register(Box::new(echo.clone())).unwrap();
    amend(&mut registry, "echo", Arc::new(advertise_host_argument)).unwrap();
    assert_eq!(
        json!(registry.definitions()),
        json!([expected_host_definition("echo")])
    );

    let token = CapabilityToken::default();
    let caller = json!({"preset": "blue"});
    assert_eq!(
        registry.call("echo", caller.clone(), &token).await.unwrap(),
        caller
    );
    assert_eq!(
        echo.calls.lock().unwrap().as_slice(),
        std::slice::from_ref(&caller),
        "dispatch without a hook"
    );

    let own_hooks = Echo {
        owns_hooks: true,
        ..Echo::new("own_hooks")
    };
    registry.register(Box::new(own_hooks.clone())).unwrap();
    amend(
        &mut registry,
        "own_hooks",
        Arc::new(advertise_host_argument),
    )
    .unwrap();

    let hook = Arc::new(TranslatePreset::default());
    let mut pipeline = HookPipeline::new();
    pipeline.add(Operation::ToolCall, hook.clone());
    registry.set_pipeline(Arc::new(pipeline));

    let effective = json!({"native": "resolved/blue"});
    assert_eq!(
        registry.call("echo", caller.clone(), &token).await.unwrap(),
        effective
    );
    assert_eq!(
        registry
            .call("own_hooks", caller.clone(), &token)
            .await
            .unwrap(),
        caller
    );
    assert_eq!(
        echo.calls.lock().unwrap().as_slice(),
        &[caller.clone(), effective.clone()],
        "dispatch through the registry hook"
    );
    assert_eq!(
        own_hooks.calls.lock().unwrap().as_slice(),
        std::slice::from_ref(&caller),
        "dispatch to a tool that owns its hooks"
    );
    assert_eq!(
        hook.calls.lock().unwrap().as_slice(),
        &[
            (Phase::Before, json!({"tool": "echo", "arguments": caller})),
            (
                Phase::After,
                json!({"tool": "echo", "arguments": effective, "result": effective})
            ),
        ]
    );
}

#[test]
fn amendments_preserve_exposure_capability_filtering_and_all_metadata_fields() {
    let mut registry = ToolRegistry::new();
    // Name, exposure, shell requirement, output schema presence, and parallel support.
    let fixtures = [
        ("direct", ToolExposure::Direct, true, true, true),
        ("open_direct", ToolExposure::Direct, false, true, false),
        ("later", ToolExposure::Deferred, true, true, true),
        ("open_later", ToolExposure::Deferred, false, false, true),
        ("hidden", ToolExposure::Hidden, false, true, true),
    ];
    for (name, exposure, requires_shell, has_output_schema, supports_parallel) in fixtures {
        let tool = Echo {
            requires_shell,
            has_output_schema,
            supports_parallel,
            ..Echo::new(name)
        };
        registry
            .try_register_with_exposure(Box::new(tool), exposure)
            .unwrap();
    }

    let allowed = CapabilityToken {
        shell: true,
        ..Default::default()
    };
    let denied = CapabilityToken {
        shell: false,
        ..Default::default()
    };
    for amended in [false, true] {
        if amended {
            for (name, ..) in fixtures {
                amend(&mut registry, name, Arc::new(advertise_host_argument)).unwrap();
            }
        }

        for (mut definitions, expected_names) in [
            (registry.definitions(), &["direct", "open_direct"][..]),
            (
                registry.definitions_for(&allowed),
                &["direct", "open_direct"],
            ),
            (registry.definitions_for(&denied), &["open_direct"]),
            (registry.search_deferred(""), &["later", "open_later"]),
            (
                registry.search_deferred_for("", &allowed),
                &["later", "open_later"],
            ),
            (registry.search_deferred_for("", &denied), &["open_later"]),
        ] {
            definitions.sort_by(|a, b| a.name.cmp(&b.name));
            let expected: Vec<_> = expected_names
                .iter()
                .map(|&name| {
                    if amended {
                        expected_host_definition(name)
                    } else {
                        json!(Echo::new(name).definition())
                    }
                })
                .collect();
            assert_eq!(json!(definitions), json!(expected), "amended: {amended}");
        }

        for (name, exposure, _, has_output_schema, supports_parallel) in fixtures {
            let metadata = registry
                .metadata(name)
                .expect("registered tool has metadata");
            assert_eq!(metadata.exposure, exposure);
            assert_eq!(
                metadata.output_schema,
                has_output_schema.then(|| json!({"type": "object", "title": name}))
            );
            assert_eq!(metadata.supports_parallel_tool_calls, supports_parallel);
            assert!(metadata.waits_for_runtime_cancellation);
        }
    }
}
