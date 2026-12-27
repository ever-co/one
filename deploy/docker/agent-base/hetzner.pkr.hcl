# ever-agent-base on Hetzner Cloud: a snapshot in the build token's project (PS §3.5, §4.1).
# The build server is labelled one.ever.co/role=image-build and deleted by Packer when the build ends.


source "hcloud" "agent" {
  token        = var.hcloud_token
  image        = var.base_upgrade ? "ubuntu-24.04" : var.hetzner_base_image
  location     = var.hetzner_location
  server_type  = var.hetzner_server_type
  server_name  = "image-build-${local.image_tag}"
  ssh_username = "root"

  server_labels = {
    "one.ever.co/role"       = "image-build"
    "one.ever.co/managed-by" = "ever-one-image-pipeline"
  }

  snapshot_name = "ever-agent-base-${var.image_version}"
  snapshot_labels = {
    "one.ever.co/role"          = "agent-image"
    "one.ever.co/managed-by"    = "ever-one-image-pipeline"
    "one.ever.co/image-family"  = "ever-agent-base"
    "one.ever.co/image-version" = var.image_version
    "one.ever.co/channel"       = var.channel
    "one.ever.co/runtime"       = local.runtime_state
    "one.ever.co/cost-center"   = "agents"
  }
}
