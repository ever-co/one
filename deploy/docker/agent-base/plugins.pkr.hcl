# ever-agent-base: the Packer plugins (all MPL-2.0). Packer itself is a build tool here, never a
# dependency of Ever One (spec 015 decision 9).
packer {
  required_version = ">= 1.11.0"
  required_plugins {
    hcloud = {
      source  = "github.com/hetznercloud/hcloud"
      version = "= 1.8.1"
    }
    proxmox = {
      source  = "github.com/hashicorp/proxmox"
      version = "= 1.2.4"
    }
    qemu = {
      source  = "github.com/hashicorp/qemu"
      version = "= 1.1.7"
    }
  }
}
