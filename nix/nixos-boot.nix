# The NixOS module for a system that a derivation boots with `rewindBoot`
# (docs/nix-builds.md). The flake gives it as `nixosModules.rewindBoot`.
{ lib, ... }:
{
  # Rewind's initramfs takes the place of the system's, so the system has
  # no initramfs. Without one, the `init` of the system is stage 2, which
  # activates the system and sets up `/etc`. A systemd initramfs does
  # that in place of stage 2, and without it systemd finds no
  # `default.target`.
  boot.initrd.enable = false;

  # The builder writes its outputs to the store, so stage 2 must not
  # remount the store read-only.
  boot.nixStoreMountOpts = [
    "nodev"
    "nosuid"
  ];

  # Rewind gives the kernel, so the system installs no boot loader.
  boot.loader.grub.enable = lib.mkDefault false;
}
