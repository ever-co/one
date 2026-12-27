# ever-agent-base: one build, every VM format (PS §4.1, §4.3; spec 020): the Hetzner snapshot, the Proxmox
# template and the qcow2 (the containerDisk wraps the qcow2; the OCI image of sandbox pods is oci/Dockerfile). Every step is a shell script under
# scripts/ (the scripts, not this file, are the image's definition, so the Packer driver can be swapped,
# spec 015 decision 9). Build one format with `packer build -only='hcloud.agent' .` or
# `-only='proxmox-clone.agent'` or `-only='qemu.agent'`.

locals {
  stage_dir     = "/tmp/agent-base"
  image_tag     = replace(var.image_version, ".", "-")
  runtime_state = var.allow_pending_runtime ? "pending" : "present"
  trust_src     = var.trust_dir != "" ? var.trust_dir : "${path.root}/files/trust-placeholder"
  formats       = { hcloud = "hetzner", "proxmox-clone" = "proxmox", qemu = "qcow2" }
  dns           = { hcloud = var.hetzner_dns, "proxmox-clone" = var.proxmox_dns, qemu = var.qemu_dns }
}

build {
  name    = "ever-agent-base"
  sources = ["source.hcloud.agent", "source.proxmox-clone.agent", "source.qemu.agent"]

  provisioner "shell" {
    inline = ["sudo mkdir -p ${local.stage_dir} && sudo chown \"$(id -u)\" ${local.stage_dir}"]
  }

  provisioner "file" {
    sources = [
      "${path.root}/versions.lock.toml",
      "${path.root}/scripts",
      "${path.root}/files",
      "${path.root}/tests",
      "${path.root}/acceptance.sh",
    ]
    destination = "${local.stage_dir}/"
  }

  provisioner "file" {
    source      = "${local.trust_src}/"
    destination = "${local.stage_dir}/trust"
  }

  # 00 … 80 (PS §4.3). The environment is the build's only input besides the uploaded files.
  provisioner "shell" {
    execute_command = "chmod +x {{ .Path }}; sudo -E env {{ .Vars }} bash '{{ .Path }}'"
    environment_vars = [
      "STAGE_DIR=${local.stage_dir}",
      "IMAGE_VERSION=${var.image_version}",
      "IMAGE_CHANNEL=${var.channel}",
      "AGENT_IMAGE_FORMAT=${local.formats[source.type]}",
      "ALLOW_PENDING_RUNTIME=${var.allow_pending_runtime}",
      "BASE_UPGRADE=${var.base_upgrade}",
      "DNS_UPSTREAMS=${join(" ", local.dns[source.type])}",
    ]
    scripts = [
      "${path.root}/scripts/00-base.sh",
      "${path.root}/scripts/10-packages.sh",
      "${path.root}/scripts/20-docker-rootless.sh",
      "${path.root}/scripts/30-node.sh",
      "${path.root}/scripts/40-rust.sh",
      "${path.root}/scripts/50-runtimes.sh",
      "${path.root}/scripts/60-ever-binaries.sh",
      "${path.root}/scripts/70-observability.sh",
      "${path.root}/scripts/80-hardening.sh",
    ]
    expect_disconnect = false
  }

  # 90: purges openssh-server, runs the image tests (IT-01…IT-17) and cleans up. It is the last step
  # that needs the SSH session: Ubuntu's ssh.service stops with KillMode=process, so this session lives
  # until the script exits, and no later provisioner connects again.
  provisioner "shell" {
    execute_command = "chmod +x {{ .Path }}; sudo -E env {{ .Vars }} bash '{{ .Path }}'"
    environment_vars = [
      "STAGE_DIR=${local.stage_dir}",
      "IMAGE_VERSION=${var.image_version}",
      "AGENT_IMAGE_FORMAT=${local.formats[source.type]}",
      "ALLOW_PENDING_RUNTIME=${var.allow_pending_runtime}",
    ]
    script            = "${path.root}/scripts/90-cleanup.sh"
    expect_disconnect = true
    skip_clean        = true
  }

  # The artefact list the workflow signs with cosign (keyless) and keeps (PS §4.1).
  post-processor "manifest" {
    output     = "${path.root}/packer-manifest.json"
    strip_path = true
    custom_data = {
      image_family  = "ever-agent-base"
      image_version = var.image_version
      channel       = var.channel
      runtime       = local.runtime_state
    }
  }
}
