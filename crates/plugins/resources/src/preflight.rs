//! The pre-flight check `resources` owns (spec 083 / H62 plan §3): `names.free`. A deploy into an
//! existing project must not take a resource name its environment already has (the app's, nor
//! the database's it creates beside it); an environment it names that does not exist yet is
//! created (said, not refused). Read as the person who asks: without `resources:read` the check
//! says nothing (their plan already lacks the permission to create).

use async_trait::async_trait;
use ever_one_core::{Authorizer as _, OneError};
use ever_one_preflight_api::{Finding, Next, PreflightCheck, PreflightInput};

use crate::{Deps, store};

/// `names.free`.
pub(crate) struct NamesFree(pub(crate) Deps);

#[async_trait]
impl PreflightCheck for NamesFree {
    fn id(&self) -> &'static str {
        "names.free"
    }

    fn applies(&self, input: &PreflightInput) -> bool {
        input.names.project_exists && !input.names.project.is_empty()
    }

    async fn check(&self, input: &PreflightInput) -> Result<Vec<Finding>, OneError> {
        if self
            .0
            .tenancy
            .authorize(&input.principal, input.workspace, "resources:read")
            .await
            .is_err()
        {
            return Ok(Vec::new());
        }
        let names = &input.names;
        let project = match self
            .0
            .projects
            .resolve(input.workspace, &names.project)
            .await
        {
            Ok(p) => p,
            Err(OneError::NotFound(_)) => return Ok(Vec::new()),
            Err(e) => return Err(e),
        };
        let mut conn = self.0.pool.acquire().await.map_err(store::pg)?;
        let Some(environment) =
            store::environment_by_name(&mut conn, input.workspace, &project.id, &names.environment)
                .await?
        else {
            return Ok(vec![Finding::info(
                self.id(),
                "environment.missing",
                &names.environment,
                format!(
                    "The environment `{}` does not exist in `{}` yet: it will be created.",
                    names.environment, project.slug
                ),
            )]);
        };
        let mut out = Vec::new();
        for name in [Some(&names.resource), names.database.as_ref()]
            .into_iter()
            .flatten()
            .filter(|n| !n.is_empty())
        {
            let taken = store::resource_by_name(&mut conn, input.workspace, &environment.id, name)
                .await?
                .is_some();
            if taken {
                out.push(
                    Finding::blocker(
                        self.id(),
                        "name.taken",
                        name,
                        format!(
                            "`{name}` is already a resource of `{}` in `{}`: choose another name.",
                            names.environment, project.slug
                        ),
                    )
                    .with_next(Next::ChangeName),
                );
            }
        }
        Ok(out)
    }
}
