use kubimo::{NotebookJob, Workspace, json_patch_macros::*, prelude::*};

use crate::context::Context;

use super::NotebookJobReconciler;

impl NotebookJobReconciler {
    pub(crate) async fn apply_owner_reference(
        &self,
        ctx: &Context,
        notebook_job: &NotebookJob,
        workspace: &Workspace,
    ) -> Result<(), kubimo::Error> {
        let namespace = notebook_job.require_namespace()?;
        if !notebook_job
            .metadata
            .owner_references
            .as_ref()
            .is_some_and(|orefs| {
                orefs.iter().any(|oref| {
                    oref.controller.is_some_and(|yes| yes)
                        && oref.kind == Workspace::kind(&())
                        && oref.name == notebook_job.spec.workspace
                })
            })
        {
            let mut owner_refs = notebook_job
                .metadata
                .owner_references
                .clone()
                .unwrap_or_default();
            owner_refs.push(workspace.static_controller_owner_ref()?);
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
