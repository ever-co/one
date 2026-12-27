# ever-agent-base as a qcow2 (spec 020 decision 3; provisioning spec §4.1): the `vm` profile on the Ubuntu
# 26.04 cloud image, built under KVM on a runner that has it (RUNNER_KVM). The qcow2 serves self-hosted and
# tenant-owned KVM targets and other clouds' image import (PS §2D, §3.9), and is wrapped as the KubeVirt
# containerDisk (containerdisk/Dockerfile). The workflow signs it with cosign (sign-blob).

source "qemu" "agent" {
  iso_url      = var.qemu_base_url
  iso_checksum = "sha256:${var.qemu_base_sha256}"
  disk_image   = true
  format       = "qcow2"
  disk_size    = "40G"
  # The cloud image is the base; the build writes a fresh, compressed disk.
  use_backing_file = false
  disk_compression = true
  accelerator      = "kvm"
  headless         = true
  cpus             = 4
  memory           = 8192
  net_device       = "virtio-net"
  disk_interface   = "virtio"
  output_directory = "${path.root}/output-qcow2"
  vm_name          = "ever-agent-base-${var.image_version}.qcow2"

  cd_label = "cidata"
  cd_content = {
    "meta-data" = "instance-id: ever-agent-base-build\nlocal-hostname: ag-image\n"
    "user-data" = templatefile("${path.root}/files/cloud/qemu/user-data.pkrtpl", { password = var.qemu_build_password })
  }

  ssh_username     = "ubuntu"
  ssh_password     = var.qemu_build_password
  ssh_timeout      = "20m"
  shutdown_command = "sudo shutdown -P now"
}
