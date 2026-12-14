use kubimo::k8s_openapi::apimachinery::pkg::apis::meta::v1::OwnerReference;
use kubimo::{NotebookJob, Workspace, json_patch_macros::*, prelude::*};

use crate::context::Context;

use super::NotebookJobReconciler;

/// The NotebookJob's owner references with its Workspace's added, or `None`
/// when it is already there.
///
/// The Workspace is its controller, unless something else already is: an
/// object has at most one controller (the apiserver refuses a second), so the
/// Workspace's reference then goes in as a plain owner, which still has the
/// NotebookJob garbage-collected with its Workspace.
fn with_workspace_owner(
    owner_refs: Option<&[OwnerReference]>,
    workspace_ref: OwnerReference,
) -> Option<Vec<OwnerReference>> {
    let owner_refs = owner_refs.unwrap_or_default();
    let owned = owner_refs
        .iter()
        .any(|oref| oref.kind == workspace_ref.kind && oref.name == workspace_ref.name);
    if owned {
        return None;
    }
    let controlled = owner_refs.iter().any(|oref| oref.controller == Some(true));
    let mut owner_refs = owner_refs.to_vec();
    owner_refs.push(OwnerReference {
        controller: if controlled {
            Some(false)
        } else {
            workspace_ref.controller
        },
        ..workspace_ref
    });
    Some(owner_refs)
}

impl NotebookJobReconciler {
    pub(crate) async fn apply_owner_reference(
        &self,
        ctx: &Context,
        notebook_job: &NotebookJob,
        workspace: &Workspace,
    ) -> Result<(), kubimo::Error> {
        let namespace = notebook_job.require_namespace()?;
        if let Some(owner_refs) = with_workspace_owner(
            notebook_job.metadata.owner_references.as_deref(),
            workspace.static_controller_owner_ref()?,
        ) {
            ctx.api_namespaced::<NotebookJob>(namespace)
                .patch_json(
                    notebook_job.name()?,
                    patch![add!(["metadata", "ownerReferences"] => owner_refs)],
                )
                .await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn oref(kind: &str, name: &str, uid: &str, controller: bool) -> OwnerReference {
        OwnerReference {
            api_version: "v1".to_string(),
            kind: kind.to_string(),
            name: name.to_string(),
            uid: uid.to_string(),
            controller: Some(controller),
            block_owner_deletion: Some(true),
        }
    }

    fn workspace_ref() -> OwnerReference {
        oref("Workspace", "bmow-x", "ws-uid", true)
    }

    #[test]
    fn the_workspace_controls_a_notebook_job_nothing_else_does() {
        assert_eq!(
            with_workspace_owner(None, workspace_ref()),
            Some(vec![workspace_ref()])
        );
        let other = oref("ConfigMap", "cm", "cm-uid", false);
        assert_eq!(
            with_workspace_owner(Some(std::slice::from_ref(&other)), workspace_ref()),
            Some(vec![other, workspace_ref()])
        );
    }

    /// A second controller is refused by the apiserver: the Workspace still
    /// owns it, for its garbage collection, without controlling it.
    #[test]
    fn another_controller_leaves_the_workspace_a_plain_owner() {
        let other = oref("Competition", "c", "c-uid", true);
        let refs =
            with_workspace_owner(Some(std::slice::from_ref(&other)), workspace_ref()).unwrap();
        assert_eq!(refs.len(), 2);
        assert_eq!(refs[0], other);
        assert_eq!(refs[1].name, "bmow-x");
        assert_eq!(refs[1].controller, Some(false));
        assert_eq!(
            refs.iter().filter(|r| r.controller == Some(true)).count(),
            1
        );
    }

    #[test]
    fn the_workspace_is_added_once() {
        for existing in [
            workspace_ref(),
            oref("Workspace", "bmow-x", "ws-uid", false),
        ] {
            assert_eq!(
                with_workspace_owner(Some(&[existing]), workspace_ref()),
                None
            );
        }
    }
}
