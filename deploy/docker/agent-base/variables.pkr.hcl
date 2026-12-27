# ever-agent-base: build variables (provisioning spec §4, spec 015 §2.1).

variable "image_version" {
  type        = string
  description = "YYYY.MM[.N] (PS §1): the month's build, or an in-month security rebuild .N."
  validation {
    condition     = can(regex("^20[0-9]{2}\\.(0[1-9]|1[0-2])(\\.[1-9][0-9]*)?$", var.image_version))
    error_message = "The image_version must be YYYY.MM or YYYY.MM.N (N from 1)."
  }
}

variable "channel" {
  type        = string
  default     = "canary"
  description = "Every build starts on canary; promotion to stable moves the label (PS §4.7)."
  validation {
    condition     = contains(["canary"], var.channel)
    error_message = "A build is always canary; promotion is a separate step (PS §4.7)."
  }
}

variable "allow_pending_runtime" {
  type        = bool
  default     = false
  description = "Build without the instance-agent binary (before the runtime has a release). The image is labelled runtime=pending and never selected by resolve_image (spec 015 decision 4)."
}

variable "base_upgrade" {
  type        = bool
  default     = false
  description = "PS A3 fallback: start from 24.04 and do-release-upgrade to 26.04 when the provider has no 26.04 image yet."
}

variable "trust_dir" {
  type        = string
  default     = ""
  description = "A local directory with the trust anchors (instance-ca.pem, enrollment-response.pub, egress-policy.pub, release-signing.pub). Empty only with allow_pending_runtime."
}

# ── Hetzner Cloud (PS §3.5, §4.1) ────────────────────────────────────────────────────────────────

variable "hcloud_token" {
  type        = string
  default     = env("HCLOUD_TOKEN")
  sensitive   = true
  description = "A read+write token of the project the snapshot belongs to (ever-one-agents-stage for canary builds)."
}

variable "hetzner_base_image" {
  type    = string
  default = "ubuntu-26.04"
}

variable "hetzner_location" {
  type    = string
  default = "fsn1"
}

variable "hetzner_server_type" {
  type    = string
  default = "cpx31"
}

variable "hetzner_dns" {
  type        = list(string)
  default     = ["185.12.64.1", "185.12.64.2", "2a01:4ff:ff00::add:1", "2a01:4ff:ff00::add:2"]
  description = "The only resolvers unbound forwards to on Hetzner (PS §3.5 firewall, §6.4)."
}

# ── Proxmox VE (PS §3.6, §4.1) ───────────────────────────────────────────────────────────────────

variable "proxmox_url" {
  type        = string
  default     = env("PROXMOX_URL")
  description = "https://<node or VIP>:8006/api2/json. The runner must trust the cluster CA (/etc/pve/pve-root-ca.pem)."
}

variable "proxmox_token_id" {
  type        = string
  default     = env("PROXMOX_TOKEN_ID")
  description = "ever-one-provisioner@pve!worker (or an image-build token with the same pool-only rights)."
}

variable "proxmox_token_secret" {
  type      = string
  default   = env("PROXMOX_TOKEN_SECRET")
  sensitive = true
}

variable "proxmox_node" {
  type    = string
  default = "node1"
}

variable "proxmox_clone_vm_id" {
  type        = number
  default     = 6900
  description = "The Ubuntu 26.04 cloud-image template in the pool (the operator uploads it)."
}

variable "proxmox_template_vm_id" {
  type        = number
  default     = 6901
  description = "The new template's VMID, inside 6900-6999 (PS §3.6 templates range)."
  validation {
    condition     = var.proxmox_template_vm_id >= 6900 && var.proxmox_template_vm_id <= 6999
    error_message = "Templates live in VMID 6900-6999 (PS §3.6)."
  }
}

variable "proxmox_pool" {
  type    = string
  default = "ever-agents"
}

variable "proxmox_storage" {
  type        = string
  default     = "ceph-vm"
  description = "Check the real id with `pvesh get /storage` (PS A11)."
}

variable "proxmox_bridge" {
  type        = string
  default     = "evagnt0"
  description = "The SDN VNet of the agent zone (PS §3.6, Q-NEW-P4)."
}

variable "proxmox_dns" {
  type        = list(string)
  default     = ["10.77.0.1"]
  description = "The agent VNet's gateway resolver, the only upstream unbound uses on Proxmox."
}

# ── qcow2 (spec 020 decision 3) ─────────────────────────────────────────────────────────────────
variable "qemu_base_url" {
  description = "The Ubuntu 26.04 cloud image (versions.lock.toml [images.ubuntu_cloud])."
  default     = "https://cloud-images.ubuntu.com/releases/26.04/release-20261016/ubuntu-26.04-server-cloudimg-amd64.img"
}

variable "qemu_base_sha256" {
  description = "Its SHA-256 (versions.lock.toml [images.ubuntu_cloud])."
  default     = "5645d0318ad21f643ebb1ac4567514620e9893380b07b0201fda163baa5b7eb5"
}

variable "qemu_build_password" {
  description = "The build VM's one-off login (the workflow generates it per build; the user is locked by 90-cleanup)."
  default     = env("QEMU_BUILD_PASSWORD")
  sensitive   = true
}

variable "qemu_dns" {
  description = "The qcow2's default upstream resolvers for unbound (a self-hosted target replaces them)."
  default     = ["1.1.1.1", "9.9.9.9"]
}
