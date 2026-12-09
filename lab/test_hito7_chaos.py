#!/usr/bin/env python3
import os
import re
import shutil
import subprocess
import sys
import tempfile
import time

sys.path.insert(0, os.path.dirname(__file__))
from vm_driver import QemuSession

TEST_HOSTNAME = os.environ.get("RASA_TEST_HOSTNAME", "rasa-lab")


def boot_root(log_name):
    vm = QemuSession(["./lab/run-qemu.sh", "--disk"], log_path=f"lab/{log_name}")
    vm.read_until(rf"{re.escape(TEST_HOSTNAME)} login:", timeout=90)
    vm.sendline("root")
    vm.read_until(r"Password:", timeout=15)
    vm.sendline("rasa")
    vm.read_until(r"#\s*$", timeout=15)
    vm.set_unique_prompt()
    return vm


def reboot_root(vm):
    vm.sendline("reboot")
    vm.read_until(rf"{re.escape(TEST_HOSTNAME)} login:", timeout=90)
    vm.sendline("root")
    vm.read_until(r"Password:", timeout=15)
    vm.sendline("rasa")
    vm.read_until(r"#\s*$", timeout=15)
    vm.set_unique_prompt()


def deploy_latest_artifacts(vm):
    print("=== Deploying latest rasa binary and 90rasa/shutdown scripts into VM ===")
    rc, out = vm.run_cmd(
        "mkdir -p /mnt/host && mount -t 9p -o trans=virtio,version=9p2000.L rasa_host /mnt/host && "
        "mkdir -p /tmp/stage/usr/local/bin /tmp/stage/usr/lib/dracut/modules.d/90rasa /tmp/stage/etc/runit/shutdown.d && "
        "cp /mnt/host/rasa/target/x86_64-unknown-linux-musl/release/rasa /tmp/stage/usr/local/bin/rasa && "
        "chmod 0755 /tmp/stage/usr/local/bin/rasa && "
        "cp /mnt/host/system/dracut/90rasa/rasa-mount.sh /tmp/stage/usr/lib/dracut/modules.d/90rasa/rasa-mount.sh && "
        "chmod 0755 /tmp/stage/usr/lib/dracut/modules.d/90rasa/rasa-mount.sh && "
        "cp /mnt/host/system/etc/runit/shutdown.d/60-umount.sh /tmp/stage/etc/runit/shutdown.d/60-umount.sh && "
        "chmod 0755 /tmp/stage/etc/runit/shutdown.d/60-umount.sh && "
        "cp /tmp/stage/usr/local/bin/rasa /usr/local/bin/rasa && "
        "umount /mnt/host && "
        "rasa gc --keep 2 && "
        "tar -C /tmp/stage -cf - . | rasa tx -m 'deploy-hardened-rasa' --rebuild-initramfs tar -C / -xpf - && "
        "rm -rf /tmp/stage",
        timeout=240,
    )
    print(out[-2000:])
    assert rc == 0, f"deploy_latest_artifacts failed with rc={rc}"
    reboot_root(vm)


def run_chaos_suite():
    # Deploy latest binary + 90rasa before running chaos & hardening tests
    vm = boot_root("hito7-deploy.log")
    try:
        deploy_latest_artifacts(vm)
        vm.sendline("poweroff")
        assert vm.wait_exit(timeout=30) == 0
    finally:
        vm.close()

    # CHAOS 1: kill -9 during rasa tx
    print("=== CHAOS 1: kill -9 during rasa tx ===")
    vm = boot_root("hito7-c1-tx.log")
    try:
        vm.sendline("rasa tx sh -c 'echo partial > /etc/partial.conf; sleep 30'")
        vm.read_until(r"@core_commit-\d+\.tmp", timeout=20)
        tx_delay = float(os.environ.get("RASA_TX_KILL_DELAY", "0.2"))
        if tx_delay > 0:
            time.sleep(tx_delay)
        vm.proc.kill()
        vm.proc.wait(timeout=10)
    finally:
        vm.close()

    vm = boot_root("hito7-c1-recover.log")
    try:
        rc, out = vm.run_cmd(
            "set -e; cat /proc/cmdline; "
            "test ! -e /etc/partial.conf; "
            "rasa list; "
            "mkdir -p /tmp/p && mount -o subvolid=5 /dev/vda2 /tmp/p && "
            "(ls -d /tmp/p/@core_commit-*.tmp 2>/dev/null && exit 1 || echo OK_NO_TMP) && "
            "umount /tmp/p && rmdir /tmp/p",
            timeout=60,
        )
        print(out)
        assert rc == 0 and "OK_NO_TMP" in out
        vm.sendline("poweroff")
        vm.wait_exit(timeout=30)
    finally:
        vm.close()

    # CHAOS 2: kill -9 during rasa rebase
    print("=== CHAOS 2: kill -9 during rasa rebase ===")
    vm = boot_root("hito7-c2-rebase.log")
    try:
        vm.sendline("rasa rebase")
        vm.read_until(r"Installing base-files", timeout=30)
        rebase_delay = float(os.environ.get("RASA_REBASE_KILL_DELAY", "0.5"))
        if rebase_delay > 0:
            time.sleep(rebase_delay)
        vm.proc.kill()
        vm.proc.wait(timeout=10)
    finally:
        vm.close()

    vm = boot_root("hito7-c2-recover.log")
    try:
        rc, out = vm.run_cmd(
            "set -e; cat /proc/cmdline; rasa list; "
            "mkdir -p /tmp/p && mount -o subvolid=5 /dev/vda2 /tmp/p && "
            "(ls -d /tmp/p/@core_commit-*.tmp 2>/dev/null && exit 1 || echo OK_NO_TMP_REBASE) && "
            "umount /tmp/p && rmdir /tmp/p",
            timeout=60,
        )
        print(out)
        assert rc == 0 and "OK_NO_TMP_REBASE" in out
        vm.sendline("poweroff")
        vm.wait_exit(timeout=30)
    finally:
        vm.close()

    # CHAOS 3: kill -9 during early boot
    print("=== CHAOS 3: kill -9 during early boot ===")
    vm_early = QemuSession(["./lab/run-qemu.sh", "--disk"], log_path="lab/hito7-c3-early.log")
    try:
        early_marker = os.environ.get("RASA_EARLY_BOOT_MARKER", r"90rasa: starting assembly")
        vm_early.read_until(early_marker, timeout=60)
        early_delay = float(os.environ.get("RASA_EARLY_BOOT_DELAY", "0"))
        if early_delay > 0:
            time.sleep(early_delay)
        vm_early.proc.kill()
        vm_early.proc.wait(timeout=10)
    finally:
        vm_early.close()

    vm = boot_root("hito7-c3-recover.log")
    try:
        rc, out = vm.run_cmd("cat /proc/cmdline && rasa doctor", timeout=60)
        print(out)
        assert rc == 0

        # EDGE 4, 5, 6: redirect_dir=off, noextract=, rasa doctor --scrub
        print("=== EDGE 4: Create directory in lowerdir and test noextract ===")
        rc, out = vm.run_cmd(
            "set -e; "
            "rasa tx -m 'dir-test' sh -c 'mkdir -p /etc/rasa-dir-test/sub && echo hello_dir > /etc/rasa-dir-test/sub/file.txt'; "
            "for i in $(seq 1 20); do ip -4 addr show eth0 | grep -q 'inet ' && break; sleep 1; done; "
            "rasa tx -m 'noextract-test' xbps-install -f -y runit-void dracut",
            timeout=240,
        )
        print(out[-2000:])
        assert rc == 0

        reboot_root(vm)

        print("=== Verifying mv from lowerdir (redirect_dir=off), noextract, and rasa doctor --scrub ===")
        rc, out = vm.run_cmd(
            "( set -e; "
            "cat /proc/cmdline; "
            "mv /etc/rasa-dir-test /etc/rasa-dir-moved && cat /etc/rasa-dir-moved/sub/file.txt && echo OK_DIR_MOVED; "
            "grep -qE 'Patched by Rasa OS|Parcheado por Rasa OS' /etc/runit/core-services/03-filesystems.sh && echo OK_03_PROTECTED; "
            "test ! -e /etc/kernel.d/post-install/20-dracut && echo OK_20_DRACUT_PROTECTED; "
            "rasa doctor --scrub )",
            timeout=120,
        )
        print(out)
        assert rc == 0 and "OK_DIR_MOVED" in out and "hello_dir" in out and "OK_03_PROTECTED" in out and "OK_20_DRACUT_PROTECTED" in out

        # HARDENING 7: Strict CLI + config.toml btrfs_opts + flock concurrency + squota
        print("=== HARDENING 7: Strict CLI, btrfs_opts, flock concurrency, squota ===")
        rc, out = vm.run_cmd(
            "( set -e; "
            "if rasa status --bogus-flag 2>/dev/null; then exit 1; else echo OK_STRICT_CLI; fi; "
            "mkdir -p /tmp/p && mount -o subvolid=5 /dev/vda2 /tmp/p; "
            "echo 'btrfs_opts = \"compress=zstd:3,noatime\"' > /tmp/p/@rasa_meta/config.toml; "
            "btrfs qgroup show /tmp/p >/dev/null && echo OK_SQUOTA_ENABLED; "
            "umount /tmp/p && rmdir /tmp/p; "
            "rasa status | grep -q 'HEAD' && echo OK_CONFIG_BTRFS_OPTS; "
            "rasa tx -m 'flock-1' sh -c 'sleep 3' & P1=$!; "
            "sleep 0.5; "
            "if rasa tx -m 'flock-2' true; then wait $P1; exit 1; else echo OK_FLOCK_CONCURRENCY; fi; "
            "wait $P1 )",
            timeout=180,
        )
        print(out)
        assert rc == 0 and "OK_STRICT_CLI" in out and "OK_SQUOTA_ENABLED" in out and "OK_CONFIG_BTRFS_OPTS" in out and "OK_FLOCK_CONCURRENCY" in out

        # HARDENING 8: promote, rollback, gc, and push lock guard
        print("=== HARDENING 8: promote, rollback, gc, and push lock guard ===")
        rc, out = vm.run_cmd(
            "( set -e; "
            "rasa gc --keep 2; "
            "PREV_HEAD=$(rasa list | awk '/default/{print $1}'); "
            "echo 'promoted-data' > /etc/rasa-promote-test.txt; "
            "rasa promote -y; "
            "NEW_HEAD=$(rasa list | awk '/default/{print $1}'); "
            "test -n \"$PREV_HEAD\" && test \"$PREV_HEAD\" != \"$NEW_HEAD\" && echo OK_PROMOTE_NEW_HEAD; "
            "rasa rollback \"$PREV_HEAD\"; "
            "rasa gc --keep 2; "
            "age-keygen -o /tmp/test-age.key 2>/tmp/test-age.pub; "
            "PUB=$(age-keygen -y /tmp/test-age.key); "
            "mkdir -p /mnt/host && mount -t 9p -o trans=virtio,version=9p2000.L rasa_host /mnt/host; "
            "mkdir -p /mnt/host/lab/remote-test; "
            "rasa remote-init /mnt/host/lab/remote-test \"$PUB\" /tmp/test-age.key; "
            "touch /mnt/host/lab/remote-test/.rasa.push.lock; "
            "if rasa push 2>/dev/null; then exit 1; else echo OK_PUSH_LOCK_GUARD; fi; "
            "rm -f /mnt/host/lab/remote-test/.rasa.push.lock; "
            "rasa push \"$PREV_HEAD\" && test ! -e /mnt/host/lab/remote-test/.rasa.push.lock && echo OK_PUSH_SUCCEEDED; "
            "rm -rf /mnt/host/lab/remote-test /tmp/test-age.key /tmp/test-age.pub; "
            "umount /mnt/host )",
            timeout=240,
        )
        print(out)
        assert rc == 0 and "OK_PROMOTE_NEW_HEAD" in out and "OK_PUSH_LOCK_GUARD" in out and "OK_PUSH_SUCCEEDED" in out

        # HARDENING 9: rasa.restore=1 without @vol_current
        print("=== HARDENING 9: rasa.restore=1 without @vol_current ===")
        rc, out = vm.run_cmd(
            "( set -e; "
            "mkdir -p /tmp/p /tmp/efi && mount -o subvolid=5 /dev/vda2 /tmp/p && mount /dev/vda1 /tmp/efi; "
            "btrfs subvolume delete /tmp/p/@vol_current; "
            "sed -i 's/default_entry: 1/default_entry: 2/' /tmp/efi/limine/limine.conf; "
            "umount /tmp/efi && umount /tmp/p && rmdir /tmp/efi /tmp/p )",
            timeout=60,
        )
        assert rc == 0

        reboot_root(vm)

        rc, out = vm.run_cmd(
            "( set -e; "
            "grep -q 'rasa.restore=1' /proc/cmdline && echo OK_RESTORE_BOOTED; "
            "mkdir -p /tmp/p && mount -o subvolid=5 /dev/vda2 /tmp/p; "
            "test -d /tmp/p/@vol_current && echo OK_VOL_CURRENT_RECREATED; "
            "umount /tmp/p && rmdir /tmp/p; "
            "rasa doctor )",
            timeout=60,
        )
        print(out)
        assert rc == 0 and "OK_RESTORE_BOOTED" in out and "OK_VOL_CURRENT_RECREATED" in out

        vm.sendline("poweroff")
        assert vm.wait_exit(timeout=30) == 0
        print("HITO 7 CHAOS & HARDENING SUITE PASSED 100%!")
    finally:
        vm.close()


def main():
    base_disk = os.path.abspath(os.environ.get("RASA_BASE_DISK", "lab/disks/rasa-lab.qcow2"))
    base_ovmf = os.path.abspath(os.environ.get("RASA_BASE_OVMF_VARS", "lab/ovmf/OVMF_VARS.4m.fd"))
    if not os.path.exists(base_disk):
        raise FileNotFoundError(f"Base QCOW2 disk not found: {base_disk}")

    tmpdir = tempfile.mkdtemp(prefix="rasa-hito7-", dir=os.path.dirname(base_disk))
    overlay_disk = os.path.join(tmpdir, "rasa-lab-test.qcow2")
    prev_disk = os.environ.get("RASA_DISK")
    prev_ovmf = os.environ.get("RASA_OVMF_VARS")

    try:
        subprocess.run(
            ["qemu-img", "create", "-f", "qcow2", "-b", base_disk, "-F", "qcow2", overlay_disk],
            check=True,
        )
        os.environ["RASA_DISK"] = overlay_disk

        if os.path.exists(base_ovmf):
            overlay_ovmf = os.path.join(tmpdir, "OVMF_VARS.4m.fd")
            shutil.copy2(base_ovmf, overlay_ovmf)
            os.environ["RASA_OVMF_VARS"] = overlay_ovmf

        run_chaos_suite()
    finally:
        if prev_disk is None:
            os.environ.pop("RASA_DISK", None)
        else:
            os.environ["RASA_DISK"] = prev_disk
        if prev_ovmf is None:
            os.environ.pop("RASA_OVMF_VARS", None)
        else:
            os.environ["RASA_OVMF_VARS"] = prev_ovmf
        shutil.rmtree(tmpdir, ignore_errors=True)


if __name__ == "__main__":
    main()
