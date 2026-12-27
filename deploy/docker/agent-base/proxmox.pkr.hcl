# ever-agent-base on Proxmox VE: a template in the pool `ever-agents` (PS §3.6, §4.1), cloned from an
# Ubuntu 26.04 cloud-image template. The build VM lives on the agent VNet (`evagnt0`) behind the
# `ever-agent` security group, like every agent VM, and becomes the template when the build ends.

source "proxmox-clone" "agent" {
  proxmox_url              = var.proxmox_url
  username                 = var.proxmox_token_id
  token                    = var.proxmox_token_secret
  insecure_skip_tls_verify = false
  node                     = var.proxmox_node
  pool                     = var.proxmox_pool

  clone_vm_id = var.proxmox_clone_vm_id
  full_clone  = true
  vm_id       = var.proxmox_template_vm_id
  vm_name     = "ever-agent-base-${local.image_tag}"

  cores           = 4
  memory          = 8192
  os              = "l26"
  qemu_agent      = true
  scsi_controller = "virtio-scsi-single"

  network_adapters {
    model    = "virtio"
    bridge   = var.proxmox_bridge
    firewall = true
  }

  cloud_init              = true
  cloud_init_storage_pool = var.proxmox_storage
  ipconfig {
    ip = "dhcp"
  }

  ssh_username = "ubuntu"

  template_name        = "ever-agent-base-${local.image_tag}"
  template_description = "ever-agent:{\"one.ever.co/role\":\"agent-image\",\"one.ever.co/image-family\":\"ever-agent-base\",\"one.ever.co/image-version\":\"${var.image_version}\",\"one.ever.co/channel\":\"${var.channel}\",\"one.ever.co/runtime\":\"${local.runtime_state}\"}"
  tags                 = "ever-agent;img-${local.image_tag};channel-${var.channel};runtime-${local.runtime_state}"
}
