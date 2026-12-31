use super::*;

struct Stub(TargetKind);

#[async_trait]
impl PrivateAppHost for Stub {
    fn kind(&self) -> TargetKind {
        self.0
    }
    async fn plan(&self, _: Request<'_>) -> Result<Bound, TargetError> {
        Err(TargetError::unsupported("test adapter"))
    }
}

#[test]
fn providers_only_add_their_kind_and_only_deployments_can_plan() -> Result<(), OneError> {
    let root = PrivateAppHosts::default();
    let node = root.bound_as_provider("target-node", &["node"])?;
    let cluster = root.bound_as_provider("kubernetes", &["kubernetes"])?;
    let deployments = root.bound_to("deployments")?;
    let other = root.bound_to("other")?;
    let adapter = || Arc::new(Stub(TargetKind::Node));
    assert!(other.register(adapter()).is_err());
    assert!(other.bound_to("deployments").is_err());
    assert!(cluster.register(adapter()).is_err());
    assert!(deployments.register(adapter()).is_err());
    assert!(deployments.host(TargetKind::Node).is_err());
    node.register(adapter())?;
    cluster.register(Arc::new(Stub(TargetKind::Kubernetes)))?;
    for kind in [TargetKind::Node, TargetKind::Kubernetes] {
        assert!(deployments.host(kind).is_ok());
        for reader in [&root, &other, &cluster, &node] {
            assert!(reader.host(kind).is_err());
        }
    }
    for kind in [TargetKind::NodePool, TargetKind::Fake, TargetKind::Gitops] {
        assert!(deployments.host(kind).is_err());
    }
    Ok(())
}
