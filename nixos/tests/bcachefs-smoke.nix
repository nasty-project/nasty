# Boots a minimal NixOS VM with our bcachefs DKMS module, formats a
# virtual disk, mounts it, and prints the raw output of `bcachefs fs usage`
# and `bcachefs show-super` so the test log captures real fixtures we can
# paste into nasty-storage parser tests.

{ pkgs, nasty-bcachefs-tools }:

pkgs.testers.runNixOSTest {
  name = "bcachefs-smoke";

  nodes.machine = {
    imports = [ ../modules/bcachefs.nix ../modules/linuxquota.nix ];
    _module.args = { inherit nasty-bcachefs-tools; };

    virtualisation.emptyDiskImages = [ 1024 ];
    virtualisation.memorySize = 1024;
  };

  testScript = ''
    machine.start()
    machine.wait_for_unit("multi-user.target")

    machine.succeed("bcachefs version | grep -F 1.40.2")
    machine.succeed("test -x /etc/systemd/system-generators/bcachefs-mount-generator")

    # Format the empty 1 GiB disk and mount it.
    machine.succeed("bcachefs format /dev/vdb")
    machine.succeed("mkdir -p /mnt/test")
    machine.succeed("mount -t bcachefs /dev/vdb /mnt/test")

    # Capture raw outputs to the test log. These are the fixtures
    # nasty-storage parsers (parse_device_table_line, parse_human_bytes,
    # parse_bcachefs_opt) need to be tested against.
    fs_usage = machine.succeed("bcachefs fs usage /mnt/test")
    show_super = machine.succeed("bcachefs show-super /dev/vdb")

    print("=== bcachefs fs usage /mnt/test ===")
    print(fs_usage)
    print("=== bcachefs show-super /dev/vdb ===")
    print(show_super)

    # Project quota end to end: NASty enforces subvolume size limits with it.
    # 1.40 gave the superblock no block device, which silently broke every
    # device-path quotactl; this fails if quota stops being reachable.
    machine.succeed("umount /mnt/test && mount -t bcachefs -o prjquota /dev/vdb /mnt/test")
    machine.succeed("echo smoke:4242 >> /etc/projid")
    machine.succeed("mkdir /mnt/test/q && setproject -P smoke /mnt/test/q")
    machine.succeed("setquota -P smoke 0 10240 0 0 /mnt/test")
    machine.succeed("dd if=/dev/zero of=/mnt/test/q/data bs=1M count=2 status=none && sync")
    report = machine.succeed("repquota -P -n /mnt/test")
    print("=== repquota -P -n /mnt/test ===")
    print(report)
    row = next(l.split() for l in report.splitlines() if l.startswith("#4242"))
    assert int(row[2]) >= 2048 and row[4] == "10240", row
  '';
}
