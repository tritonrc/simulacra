// A host can add files to a native child's `/proc`; the child's own file tools
// and scripts reach them, under the child's own path grants.
#[allow(dead_code)] // the shared support file serves more tests than this module uses
mod child_proc_files {
    use super::*;
    include!("child_environment_support.rs");

    struct Named(String);

    impl simulacra_vfs::HostProcFile for Named {
        fn read(&self) -> Result<Vec<u8>, simulacra_types::VfsError> {
            Ok(self.0.clone().into_bytes())
        }
    }

    fn config(paths_read: &str) -> SimulacraConfig {
        s060_parse_runtime_config(&format!(
            r#"
[project]
name = "child-proc-files"

[agent_types.root]
model = "parent-model"
allowed_child_placements = ["workspace"]

[child_placements.workspace]
backend = "native"
model = "child-model"

[child_placements.workspace.capabilities]
javascript = true
paths_read = ["/workspace/**"{paths_read}]
"#
        ))
    }

    /// One child whose host file is `name`, making one tool call; what the
    /// tool answered, and how the child ended.
    async fn call(
        name: &'static str,
        paths_read: &str,
        tool: &'static str,
        arguments: serde_json::Value,
    ) -> (Vec<String>, String, serde_json::Value) {
        let seen: ChildEnvRequests = Arc::default();
        let harness = child_env_harness_with_config(
            config(paths_read),
            Some(child_env_provider(move |spawn| {
                let file: Arc<dyn simulacra_vfs::HostProcFile> =
                    Arc::new(Named(child_env_marker_for(spawn)));
                Ok(simulacra_runtime::ChildFsEnvironment {
                    vfs: child_env_vfs_with_marker("inner"),
                    file_presenter: None,
                    skills: None,
                    proc_files: [(name.to_owned(), file)].into(),
                })
            })),
            child_env_vfs_with_marker("factory-shared"),
            move |_| child_env_call_then_finish(tool, arguments.clone()),
            Arc::clone(&seen),
            ChildEnvTools::default(),
        );
        let (id, joined) = child_env_spawn_and_join(&harness, "proc_files").await;
        let answers = child_env_tool_messages(&seen);
        finish_child_cell_identity_harness(harness).await;
        (answers, id.0, joined)
    }

    const PROC: &str = r#", "/proc", "/proc/**""#;

    #[tokio::test]
    async fn a_child_reads_its_own_host_file_with_file_read() {
        let (answers, id, _) =
            call("usage", PROC, "file_read", serde_json::json!({"path": "/proc/usage"})).await;
        assert_eq!(answers, vec![format!("for {id}")]);
    }

    #[tokio::test]
    async fn a_child_reads_its_own_host_file_from_a_script() {
        let code = "fs.readFileSync('/proc/usage', 'utf8')";
        let (answers, id, _) =
            call("usage", PROC, "js_exec", serde_json::json!({ "code": code })).await;
        assert!(answers[0].contains(&format!("for {id}")), "{answers:?}");
    }

    #[tokio::test]
    async fn a_child_lists_proc_with_no_mailbox_directory_present() {
        let (answers, _, _) =
            call("usage", PROC, "list_dir", serde_json::json!({"path": "/proc"})).await;
        let lines: Vec<&str> = answers[0].lines().collect();
        assert!(lines.contains(&"mailbox/") && lines.contains(&"usage"), "{answers:?}");
    }

    #[tokio::test]
    async fn a_child_not_granted_proc_is_denied_its_host_file() {
        let (answers, id, _) =
            call("usage", "", "file_read", serde_json::json!({"path": "/proc/usage"})).await;
        assert!(!answers[0].contains(&id), "{answers:?}");
        assert!(answers[0].to_lowercase().contains("denied"), "{answers:?}");
    }

    #[tokio::test]
    async fn a_host_file_named_like_a_proc_entry_fails_the_spawn() {
        let (answers, _, joined) =
            call("budget", PROC, "file_read", serde_json::json!({"path": "/proc/usage"})).await;
        assert!(answers.is_empty());
        assert_eq!(joined["status"], "failed");
        assert!(joined["message"].as_str().unwrap().contains("/proc/budget"), "{joined}");
    }
}
