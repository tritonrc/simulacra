// A host keeps one task factory across many wakes while its skill shelf
// changes, so the environment it answers with can name the skills this spawn
// may discover. "Offered" is read off the child's own first model request: the
// `Skill` tool definition its provider was handed.
#[allow(dead_code)] // the shared support file serves more tests than this module uses
mod child_environment_skills {
    use super::*;
    include!("child_environment_support.rs");

    fn skills_config(placement_skills: &[&str], capability_line: &str) -> SimulacraConfig {
        let listed = placement_skills
            .iter()
            .map(|name| format!("\"{name}\""))
            .collect::<Vec<_>>()
            .join(", ");
        s060_parse_runtime_config(&format!(
            r#"
[project]
name = "child-environment-skills"

[agent_types.root]
model = "parent-model"
allowed_child_placements = ["workspace"]

[child_placements.workspace]
backend = "native"
model = "child-model"
skills = [{listed}]

[child_placements.workspace.capabilities]
paths_write = ["/workspace/**"]
{capability_line}
"#
        ))
    }

    /// A filesystem whose shelf holds exactly these skills.
    fn shelf_with(names: &[&str]) -> Arc<dyn VirtualFs> {
        let vfs = child_env_vfs_with_marker("shelf");
        vfs.mkdir("/skills").expect("skills root should be created");
        for name in names {
            let disabled = *name == "manual";
            let dir = if *name == "zulu" {
                vfs.mkdir("/skills/group").unwrap();
                "group/other"
            } else {
                *name
            };
            vfs.mkdir(&format!("/skills/{dir}"))
                .expect("skill directory should be created");
            vfs.write(
                &format!("/skills/{dir}/SKILL.md"),
                format!("---\nname: {name}\ndescription: The {name} skill.\ndisable_model_invocation: {disabled}\n---\n\nBody of {name}.\n")
                    .as_bytes(),
            )
            .expect("skill should be written");
        }
        vfs
    }

    struct SkillsRun {
        joined: serde_json::Value,
        requests: usize,
        results: Vec<Message>,
        skill_tool_descriptions: Vec<String>,
    }

    /// Runs one child under a placement listing `placement_skills`, whose host
    /// answers with `shelf` as `/skills` and `answer` as the skills override.
    async fn run_child(
        placement_skills: &[&str],
        capability_line: &str,
        shelf: &[&str],
        answer: Option<Vec<String>>,
    ) -> SkillsRun {
        run_script(
            placement_skills,
            &format!("paths_read = [\"/workspace/**\", \"/skills/**\"]\n{capability_line}"),
            shelf,
            answer,
            child_env_read_marker,
        )
        .await
    }

    async fn run_script(
        placement_skills: &[&str],
        capability_line: &str,
        shelf: &[&str],
        answer: Option<Vec<String>>,
        script: fn(usize) -> Vec<ProviderResponse>,
    ) -> SkillsRun {
        let seen: ChildEnvRequests = Arc::default();
        let tools: ChildEnvTools = Arc::default();
        let shelf_vfs = shelf_with(shelf);
        let harness = child_env_harness_with_config(
            skills_config(placement_skills, capability_line),
            Some(child_env_provider(move |_spawn| {
                Ok(simulacra_runtime::ChildFsEnvironment {
                    proc_files: Default::default(),
                    vfs: Arc::clone(&shelf_vfs),
                    file_presenter: None,
                    skills: answer.clone(),
                })
            })),
            child_env_vfs_with_marker("factory-shared"),
            script,
            Arc::clone(&seen),
            Arc::clone(&tools),
        );
        let (_id, joined) = child_env_spawn_and_join(&harness, "skills").await;
        finish_child_cell_identity_harness(harness).await;
        let requests = seen.lock().unwrap().len();
        let skill_tool_descriptions = tools
            .lock()
            .unwrap()
            .first()
            .map(|first| {
                first
                    .iter()
                    .filter(|tool| tool.name == "Skill")
                    .map(|tool| tool.description.clone())
                    .collect()
            })
            .unwrap_or_default();
        SkillsRun {
            joined,
            requests,
            results: seen.lock().unwrap().last().into_iter().flatten()
                .filter(|message| message.role == Role::Tool)
                .cloned()
                .collect(),
            skill_tool_descriptions,
        }
    }

    #[tokio::test]
    async fn a_provider_skills_list_replaces_the_placements_and_is_what_the_child_is_offered() {
        let run = run_child(
            &["stale"],
            "",
            &["fresh", "other"],
            Some(vec!["fresh".into()]),
        ).await;

        assert_eq!(run.joined["status"], "completed", "got {}", run.joined);
        assert!(run.requests > 0, "the child should have reached its model");
        assert_eq!(run.skill_tool_descriptions.len(), 1);
        let offered = &run.skill_tool_descriptions[0];
        assert!(offered.contains("- fresh: The fresh skill."), "got {offered}");
        assert!(!offered.contains("stale"), "got {offered}");
        assert!(!offered.contains("other"), "got {offered}");
    }

    #[tokio::test]
    async fn without_a_provider_skills_list_the_placements_list_still_has_to_be_discoverable() {
        let run = run_script(
            &["stale"],
            r#"paths_read = ["/workspace/**"]"#,
            &["fresh"],
            None,
            child_env_read_marker,
        )
        .await;

        assert_eq!(run.joined["status"], "failed", "got {}", run.joined);
        let message = run.joined["message"].as_str().unwrap_or_default();
        assert!(
            message.contains("stale") && message.contains("no valid /skills/stale/SKILL.md"),
            "the failure should name the placement's undiscoverable skill, got {}",
            run.joined
        );
        assert_eq!(run.requests, 0, "the child must never reach its model");
    }

    #[tokio::test]
    async fn an_empty_provider_skills_list_offers_the_child_no_skills() {
        let run = run_child(&["fresh"], "", &["fresh"], Some(vec![])).await;

        assert_eq!(run.joined["status"], "completed", "got {}", run.joined);
        assert!(run.requests > 0, "the child should have reached its model");
        assert!(
            run.skill_tool_descriptions.is_empty(),
            "no Skill tool should be offered, got {:?}",
            run.skill_tool_descriptions
        );
    }

    #[tokio::test]
    async fn a_provider_skills_list_is_still_filtered_by_the_placements_skill_patterns() {
        let run = run_child(
            &["stale"],
            r#"skill_patterns = ["skill:allowed"]"#,
            &["allowed", "denied"],
            Some(vec!["allowed".into(), "denied".into()]),
        )
        .await;

        assert_eq!(run.joined["status"], "completed", "got {}", run.joined);
        assert_eq!(run.skill_tool_descriptions.len(), 1);
        let offered = &run.skill_tool_descriptions[0];
        assert!(offered.contains("- allowed: The allowed skill."), "got {offered}");
        assert!(!offered.contains("denied"), "got {offered}");
    }

    #[tokio::test]
    async fn s073_workspace_only_child_can_read_marker_without_skill_tool() {
        let run = run_script(
            &["fresh"],
            r#"paths_read = ["/workspace/**"]"#,
            &["fresh"],
            None,
            child_env_read_marker,
        )
        .await;
        assert_eq!(run.joined["status"], "completed", "{}", run.joined);
        assert!(run.results[0].content.contains("shelf"));
        assert!(run.skill_tool_descriptions.is_empty(), "{:?}", run.skill_tool_descriptions);
    }

    #[tokio::test]
    async fn s073_partial_reads_filter_host_shelf_in_order() {
        check_partial_reads(true).await;
    }

    #[tokio::test]
    async fn s073_partial_reads_filter_placement_shelf_in_order() {
        check_partial_reads(false).await;
    }

    async fn check_partial_reads(host: bool) {
        let listed = ["zulu", "hidden", "denied", "manual", "alpha"];
        let run = run_script(
            if host { &["stale"] } else { &listed },
            r#"paths_read = ["/skills/group/other/SKILL.md", "/skills/hidden/notes", "/skills/denied/**", "/skills/manual/**", "/skills/alpha/**"]
skill_patterns = ["skill:zulu", "skill:hidden", "skill:manual", "skill:alpha"]"#,
            &listed,
            host.then(|| listed.iter().map(|name| name.to_string()).collect()),
            |_| {
                let mut script = child_env_call_then_finish("Skill", serde_json::json!({"command": "zulu"}));
                script[1].message.tool_calls.push(ToolCallMessage {
                    id: "guess".into(),
                    name: "Skill".into(),
                    arguments: serde_json::json!({"command": "hidden"}),
                });
                script
            },
        )
        .await;
        assert_eq!(run.joined["status"], "completed", "{}", run.joined);
        let offered = &run.skill_tool_descriptions[0];
        assert!(offered.find("- zulu:").unwrap() < offered.find("- alpha:").unwrap());
        let result = |id: &str| {
            &run.results.iter().find(|msg| msg.tool_call_id.as_deref() == Some(id))
                .expect("child should receive the tool result").content
        };
        assert!(result("call-Skill").contains("Body of zulu."), "{:?}", run.results);
        assert!(!result("guess").contains("Body of hidden."));
        assert!(!offered.contains("denied") && !offered.contains("hidden") && !offered.contains("manual"), "{offered}");
    }
}
