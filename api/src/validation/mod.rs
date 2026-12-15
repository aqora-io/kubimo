use kube::core::Rule;

pub fn budget_selector_not_empty() -> Rule {
    Rule::new(include_str!("./budget_selector_not_empty.cel"))
        .message("budget selector must not be empty")
        .field_path(".spec.selector")
}

pub fn workspace_restore_from_not_indexer_prefix() -> Rule {
    Rule::new(include_str!(
        "./workspace_restore_from_not_indexer_prefix.cel"
    ))
    .message("the workspace's own indexer must not write to the restoreFrom archive location")
    .field_path(".spec.restoreFrom")
}

/// A workspace's pods, pool claims and notebook environments are all built for
/// its runtime's sandbox backend, so the runtime cannot change in place.
/// Compared resolved, absent being `Uv`: under server-side apply, a client that
/// starts or stops sending the default changes nothing and is not refused.
pub fn workspace_immutable_fields() -> Rule {
    Rule::new(include_str!("./workspace_immutable_fields.cel"))
        .message("workspace pythonRuntime is immutable")
        .field_path(".spec.pythonRuntime")
}

pub fn runner_immutable_fields() -> Rule {
    Rule::new(include_str!("./runner_immutable_fields.cel"))
        .message("workspace is immutable")
        .field_path(".spec.workspace")
}

/// Render is excluded from pools: a renderer's slot is bound read-only at
/// publish time, but a warm pod's anonymous slot is published read-write long
/// before any Runner exists, so a pooled renderer would lose that guarantee.
pub fn pool_command_not_render() -> Rule {
    Rule::new(include_str!("./pool_command_not_render.cel"))
        .message("pool command must be Edit or Run")
        .field_path(".spec.command")
}

/// A warm pod's command and sandbox backend are baked at creation, so a pool
/// that changed either in place would claim pods built for the old spec;
/// replicas, resources and sidecars may change (the pool controller retires
/// drifted warm pods). The runtime is compared resolved, as on a Workspace.
pub fn pool_immutable_fields() -> Rule {
    Rule::new(include_str!("./pool_immutable_fields.cel"))
        .message("pool command and pythonRuntime are immutable")
        .field_path(".spec.command")
}

/// Warm pods are named `<pool>-<8 hex>`, and each is routed through a Service
/// named after it, so the pool name plus that suffix must be a DNS-1035 label.
pub fn pool_name_is_a_service_name() -> Rule {
    Rule::new(include_str!("./pool_name_is_a_service_name.cel"))
        .message("pool name must be a DNS-1035 label of at most 54 characters")
}

/// See [`runner_max_memory_greater_than_min`].
pub fn pool_max_memory_greater_than_min() -> Rule {
    Rule::new(include_str!("./pool_max_memory_greater_than_min.cel"))
        .message("pool max memory must be greater than or equal to min memory")
        .field_path(".spec.memory.max")
}

/// See [`runner_max_memory_greater_than_min`].
pub fn pool_max_cpu_greater_than_min() -> Rule {
    Rule::new(include_str!("./pool_max_cpu_greater_than_min.cel"))
        .message("pool max cpu must be greater than or equal to min cpu")
        .field_path(".spec.cpu.max")
}

/// `max >= min`, expressed as "min is not greater than max".
///
/// Written that way because the quantity library offers only `isGreaterThan`
/// and `isLessThan`, with no `>=`. Comparing `max.isGreaterThan(min)` instead
/// would be strict, which contradicts the message: a runner pinned to an
/// exact size — `min == max`, which is how a runner that must not burst is
/// written, and what a platform that sizes requests and limits alike produces
/// — was refused at admission by a rule whose message promised "greater than
/// or equal to".
pub fn runner_max_memory_greater_than_min() -> Rule {
    Rule::new(include_str!("./runner_max_memory_greater_than_min.cel"))
        .message("runner max memory must be greater than or equal to min memory")
        .field_path(".spec.memory.max")
}

/// See [`runner_max_memory_greater_than_min`].
pub fn runner_max_cpu_greater_than_min() -> Rule {
    Rule::new(include_str!("./runner_max_cpu_greater_than_min.cel"))
        .message("runner max cpu must be greater than or equal to min cpu")
        .field_path(".spec.cpu.max")
}

/// The Job is named `<name>-import`, and a Job name becomes a pod label value,
/// which Kubernetes caps at 63 characters. Refusing a longer name at admission
/// beats a Job create that fails forever without a status.
pub fn import_job_name_length() -> Rule {
    Rule::new(include_str!("./import_job_name_length.cel"))
        .message("import job name must be at most 56 characters")
}

/// The S3 client parses a key into a path before fetching it: it drops a
/// leading or trailing `/` (fetching another object than the one named) and
/// refuses empty, `.` and `..` segments and control characters. Refused here,
/// such a key never gets as far as a Job.
pub fn import_job_input_key() -> Rule {
    Rule::new(include_str!("./import_job_input_key.cel"))
        .message(
            "import job input key must not start or end with /, or have empty, . or .. segments or control characters",
        )
        .field_path(".spec.files")
}

/// Somewhere under the workspace root. The importer checks the resolved path
/// again; this keeps an obviously bad one from ever becoming a Job.
pub fn import_job_output_path() -> Rule {
    Rule::new(include_str!("./import_job_output_path.cel"))
        .message(
            "import job output path must be a relative file path without empty, . or .. segments",
        )
        .field_path(".spec.files")
}

/// Two files written to one path would leave only the last of them.
pub fn import_job_unique_output_paths() -> Rule {
    Rule::new(include_str!("./import_job_unique_output_paths.cel"))
        .message("import job output paths must be unique")
        .field_path(".spec.files")
}

/// The importer picks a converted file's input format from its key's
/// extension, the formats `marimo convert` reads.
pub fn import_job_convert_input() -> Rule {
    Rule::new(include_str!("./import_job_convert_input.cel"))
        .message(
            "import job file to convert must have an input key ending with .ipynb, .md, .qmd or .py",
        )
        .field_path(".spec.files")
}

/// `marimo convert` only writes marimo notebooks.
pub fn import_job_convert_output() -> Rule {
    Rule::new(include_str!("./import_job_convert_output.cel"))
        .message("import job file to convert must have an output path ending with .py")
        .field_path(".spec.files")
}

/// See [`runner_max_memory_greater_than_min`]: the same rule, since a Job whose
/// requests exceed its limits is refused and never runs.
pub fn import_job_max_memory_greater_than_min() -> Rule {
    Rule::new(include_str!("./runner_max_memory_greater_than_min.cel"))
        .message("import job max memory must be greater than or equal to min memory")
        .field_path(".spec.memory.max")
}

/// See [`import_job_max_memory_greater_than_min`].
pub fn import_job_max_cpu_greater_than_min() -> Rule {
    Rule::new(include_str!("./runner_max_cpu_greater_than_min.cel"))
        .message("import job max cpu must be greater than or equal to min cpu")
        .field_path(".spec.cpu.max")
}

/// An import runs once; its Job is never re-created or updated, so an edited
/// spec would describe something that never happens.
pub fn import_job_immutable() -> Rule {
    Rule::new(include_str!("./import_job_immutable.cel"))
        .message("import job spec is immutable")
        .field_path(".spec")
}

/// The Job is named `<name>-notebook`, and a Job name becomes a pod label
/// value, which Kubernetes caps at 63 characters. See
/// [`import_job_name_length`].
pub fn notebook_job_name_length() -> Rule {
    Rule::new(include_str!("./notebook_job_name_length.cel"))
        .message("notebook job name must be at most 54 characters")
}

/// A `.py` notebook somewhere under the workspace root. The runner script
/// checks the resolved path again (a symlink may still point out); this keeps
/// an obviously bad one from ever becoming a Job. Only `.py`: a markdown
/// notebook's environment is synced through a carrier file written next to
/// it, and the workspace is mounted read-only. No `$`: Kubernetes expands
/// `$(VAR)` in a container's command and env values, which the path is passed
/// through, so `$(X).py` could run another notebook.
pub fn notebook_job_notebook_path() -> Rule {
    Rule::new(include_str!("./notebook_job_notebook_path.cel"))
        .message(
            "notebook job notebook must be a relative path to a .py file without empty, . or .. segments, $ or control characters",
        )
        .field_path(".spec.notebook")
}

/// A Workspace name (a DNS-1123 subdomain, as every object name is): one
/// that can't name a Workspace would fail every reconcile before the missing
/// Workspace's grace could end it, and the spec is immutable.
pub fn notebook_job_workspace() -> Rule {
    Rule::new(include_str!("./notebook_job_workspace.cel"))
        .message("notebook job workspace must be a valid Workspace name")
        .field_path(".spec.workspace")
}

/// A dotted Python module name, as `python -m` takes it: what start.sh and
/// the runner script pass on as an argument, so nothing else gets through.
pub fn notebook_job_module() -> Rule {
    Rule::new(include_str!("./notebook_job_module.cel"))
        .message("notebook job module must be a dotted Python module name")
        .field_path(".spec.module")
}

/// A run happens once; its Job is never re-created or updated, so an edited
/// spec would describe something that never happens. The same rule as
/// [`import_job_immutable`].
pub fn notebook_job_immutable() -> Rule {
    Rule::new(include_str!("./import_job_immutable.cel"))
        .message("notebook job spec is immutable")
        .field_path(".spec")
}

/// See [`runner_max_memory_greater_than_min`].
pub fn notebook_job_max_memory_greater_than_min() -> Rule {
    Rule::new(include_str!("./runner_max_memory_greater_than_min.cel"))
        .message("notebook job max memory must be greater than or equal to min memory")
        .field_path(".spec.memory.max")
}

/// See [`runner_max_memory_greater_than_min`].
pub fn notebook_job_max_cpu_greater_than_min() -> Rule {
    Rule::new(include_str!("./runner_max_cpu_greater_than_min.cel"))
        .message("notebook job max cpu must be greater than or equal to min cpu")
        .field_path(".spec.cpu.max")
}

pub fn log_level() -> Rule {
    Rule::new(include_str!("./log_level.cel"))
        .message("logLevel must be one of: Debug, Info, Warn, Error, Critical")
        .field_path(".spec.logLevel")
}

#[cfg(test)]
mod tests {
    use super::*;
    use cel_interpreter::Program;

    fn test_compiles(rule: Rule) {
        if let Err(e) = Program::compile(&rule.rule) {
            panic!("{e}")
        }
    }

    #[test]
    fn test_runner_cel_compiles() {
        test_compiles(workspace_restore_from_not_indexer_prefix());
        test_compiles(workspace_immutable_fields());
        test_compiles(budget_selector_not_empty());
        test_compiles(runner_immutable_fields());
        test_compiles(runner_max_memory_greater_than_min());
        test_compiles(runner_max_cpu_greater_than_min());
        test_compiles(pool_command_not_render());
        test_compiles(pool_immutable_fields());
        test_compiles(pool_max_memory_greater_than_min());
        test_compiles(pool_max_cpu_greater_than_min());
        test_compiles(import_job_name_length());
        test_compiles(import_job_input_key());
        test_compiles(import_job_max_memory_greater_than_min());
        test_compiles(import_job_max_cpu_greater_than_min());
        test_compiles(import_job_output_path());
        test_compiles(import_job_unique_output_paths());
        test_compiles(import_job_convert_input());
        test_compiles(import_job_convert_output());
        test_compiles(import_job_immutable());
        test_compiles(log_level());
        test_compiles(pool_name_is_a_service_name());
        test_compiles(notebook_job_name_length());
        test_compiles(notebook_job_notebook_path());
        test_compiles(notebook_job_workspace());
        test_compiles(notebook_job_module());
        test_compiles(notebook_job_immutable());
        test_compiles(notebook_job_max_memory_greater_than_min());
        test_compiles(notebook_job_max_cpu_greater_than_min());
    }

    fn admits_notebook(rule: &Rule, spec: serde_json::Value) -> bool {
        use cel_interpreter::{Context, Value};
        let mut ctx = Context::default();
        ctx.add_variable(
            "self",
            serde_json::json!({"metadata": {"name": "nj"}, "spec": spec}),
        )
        .unwrap();
        Program::compile(&rule.rule).unwrap().execute(&ctx).unwrap() == Value::Bool(true)
    }

    #[test]
    fn notebook_job_modules_are_dotted_python_names() {
        let rule = notebook_job_module();
        assert!(admits_notebook(
            &rule,
            serde_json::json!({"notebook": "nb.py"})
        ));
        for module in ["aqora", "aqora.competitions.evaluate", "_m.x2"] {
            assert!(
                admits_notebook(
                    &rule,
                    serde_json::json!({"notebook": "nb.py", "module": module})
                ),
                "{module}"
            );
        }
        for module in ["", "-m", "a..b", ".a", "a.", "2a", "a b", "a;rm", "a-b"] {
            assert!(
                !admits_notebook(
                    &rule,
                    serde_json::json!({"notebook": "nb.py", "module": module})
                ),
                "{module:?}"
            );
        }
    }

    #[test]
    fn notebook_job_notebooks_are_relative_python_files() {
        let rule = notebook_job_notebook_path();
        for path in [
            "nb.py",
            "verify/My Verifier.py",
            "a/.hidden.py",
            "-odd.py",
            "a..b.py",
        ] {
            assert!(
                admits_notebook(&rule, serde_json::json!({"notebook": path})),
                "{path}"
            );
        }
        for path in [
            "/abs.py",
            "../a.py",
            "a/../b.py",
            "a/./b.py",
            "a//b.py",
            "./a.py",
            "a/",
            "..",
            "nb.md",
            "nb.ipynb",
            "nb",
            "a\tb.py",
            "a\u{7f}.py",
            "$(EXAMPLE).py",
            "a/$$.py",
            "$HOME.py",
        ] {
            assert!(
                !admits_notebook(&rule, serde_json::json!({"notebook": path})),
                "{path:?}"
            );
        }
    }

    #[test]
    fn notebook_job_workspaces_are_object_names() {
        let rule = notebook_job_workspace();
        let long = "a".repeat(253);
        for workspace in ["ws", "my-workspace", "a.b-c.d", "0a", long.as_str()] {
            assert!(
                admits_notebook(
                    &rule,
                    serde_json::json!({"workspace": workspace, "notebook": "nb.py"})
                ),
                "{workspace}"
            );
        }
        let too_long = "a".repeat(254);
        for workspace in [
            "",
            "-a",
            "a-",
            "A",
            "a_b",
            "a..b",
            ".a",
            "a/b",
            "a b",
            too_long.as_str(),
        ] {
            assert!(
                !admits_notebook(
                    &rule,
                    serde_json::json!({"workspace": workspace, "notebook": "nb.py"})
                ),
                "{workspace:?}"
            );
        }
    }

    #[test]
    fn notebook_job_names_leave_room_for_their_job_suffix() {
        use cel_interpreter::{Context, Value};
        let program = Program::compile(&notebook_job_name_length().rule).unwrap();
        let accepts = |name: &str| {
            let mut ctx = Context::default();
            ctx.add_variable("self", serde_json::json!({"metadata": {"name": name}}))
                .unwrap();
            program.execute(&ctx).unwrap() == Value::Bool(true)
        };
        assert!(accepts(&"a".repeat(54)));
        assert!(!accepts(&"a".repeat(55)));
        // `<name>-notebook` is then a valid label value.
        assert_eq!(format!("{}-notebook", "a".repeat(54)).len(), 63);
    }

    /// Warm pods are named `<pool>-<8 hex>`, and each pod's Service after the
    /// pod, so the pool name must leave room for a valid Service name.
    #[test]
    fn pool_names_leave_room_for_their_warm_pods_service_names() {
        use cel_interpreter::{Context, Value};
        let program = Program::compile(&pool_name_is_a_service_name().rule).unwrap();
        let accepts = |name: &str| {
            let mut ctx = Context::default();
            ctx.add_variable("self", serde_json::json!({"metadata": {"name": name}}))
                .unwrap();
            program.execute(&ctx).unwrap() == Value::Bool(true)
        };
        assert!(accepts("runner"));
        assert!(accepts("runner-conda-view"));
        assert!(accepts(&"a".repeat(54)));
        assert!(!accepts(&"a".repeat(55)));
        assert!(!accepts("1runner"));
        assert!(!accepts("runner.view"));
        assert!(!accepts("runner-"));
    }

    /// Whether `rule` admits an ImportJob with `files`, each given as
    /// `(key, output path, convert)`. `None` leaves `convert` out.
    fn admits(rule: &Rule, files: &[(&str, &str, Option<bool>)]) -> bool {
        use cel_interpreter::{Context, Value};
        let files: Vec<_> = files
            .iter()
            .map(|(key, path, convert)| {
                let mut file = serde_json::json!({
                    "input": {"s3": {"bucket": "b", "key": key, "secretName": "s"}},
                    "output": {"path": path},
                });
                if let Some(convert) = convert {
                    file["convert"] = serde_json::json!(convert);
                }
                file
            })
            .collect();
        let mut ctx = Context::default();
        ctx.add_variable("self", serde_json::json!({"spec": {"files": files}}))
            .unwrap();
        Program::compile(&rule.rule).unwrap().execute(&ctx).unwrap() == Value::Bool(true)
    }

    /// Only keys the S3 client fetches as named.
    #[test]
    fn import_job_input_keys_are_fetched_as_named() {
        let rule = import_job_input_key();
        for key in [
            "a.csv",
            "in/My Notebook.ipynb",
            "a/.hidden",
            "-odd",
            "a..b",
            "a/b.c/d",
        ] {
            assert!(admits(&rule, &[(key, "a", None)]), "{key}");
        }
        for key in [
            "/a.csv", "a/", "a//b", "./a", "a/./b", "a/../b", "..", ".", "a\tb", "a\u{7f}b",
        ] {
            assert!(
                !admits(&rule, &[("ok", "a", None), (key, "b", None)]),
                "{key:?}"
            );
        }
    }

    #[test]
    fn import_job_output_paths_stay_relative() {
        let rule = import_job_output_path();
        for path in ["a.py", "data/My File.csv", "a/.hidden", "-odd.txt", "a..b"] {
            assert!(admits(&rule, &[("k", path, None)]), "{path}");
        }
        for path in [
            "/abs.py",
            "../a.py",
            "a/../b.py",
            "a/./b.py",
            "a//b.py",
            "./a.py",
            "a/",
            ".",
            "..",
        ] {
            assert!(!admits(&rule, &[("k", path, None)]), "{path}");
        }
    }

    #[test]
    fn import_job_output_paths_are_unique() {
        let rule = import_job_unique_output_paths();
        assert!(admits(&rule, &[("a", "a.py", None), ("b", "b.py", None)]));
        assert!(!admits(
            &rule,
            &[
                ("a", "a.py", None),
                ("b", "b.py", None),
                ("c", "a.py", Some(true)),
            ]
        ));
    }

    /// Only a converted file is held to `marimo convert`'s formats; a copied
    /// one can be anything.
    #[test]
    fn only_converted_files_are_held_to_marimo_convert_formats() {
        let input = import_job_convert_input();
        let output = import_job_convert_output();
        for key in ["a.ipynb", "a.md", "a.qmd", "My Script.py"] {
            assert!(admits(&input, &[(key, "a.py", Some(true))]), "{key}");
        }
        assert!(!admits(&input, &[("a.txt", "a.py", Some(true))]));
        assert!(!admits(&output, &[("a.ipynb", "a.ipynb", Some(true))]));
        for convert in [None, Some(false)] {
            assert!(admits(&input, &[("a.txt", "a.txt", convert)]));
            assert!(admits(&output, &[("a.ipynb", "a.ipynb", convert)]));
        }
    }

    /// `convert: null` means what the controller reads it as: absent, a copy.
    #[test]
    fn a_null_convert_is_a_copy() {
        use cel_interpreter::{Context, Value};
        let mut ctx = Context::default();
        let file = serde_json::json!({
            "input": {"s3": {"bucket": "b", "key": "a.txt", "secretName": "s"}},
            "output": {"path": "a.txt"},
            "convert": null,
        });
        ctx.add_variable("self", serde_json::json!({"spec": {"files": [file]}}))
            .unwrap();
        for rule in [import_job_convert_input(), import_job_convert_output()] {
            let result = Program::compile(&rule.rule).unwrap().execute(&ctx);
            assert_eq!(result.unwrap(), Value::Bool(true), "{}", rule.rule);
        }
    }
}
