import os
from pathlib import Path
import subprocess
import shutil
import tempfile
import unittest


SCRIPT = Path(__file__).with_name('prepare-native-tools.sh')
SESSION_TOOLS = ['supervisord', 'supervisorctl', 'Xorg', 'xauth', 'dbus-run-session',
                 'dbus-launch', 'startplasma-x11', 'kwin_x11', 'plasmashell',
                 'kwriteconfig5', 'pipewire', 'pipewire-pulse', 'wireplumber',
                 'pactl', 'useradd', 'flatpak', 'gpg', 'rclone', 'xdg-mime',
                 'update-mime-database', 'cc', 'make', 'ar', 'curl', 'xz']


class PrepareNativeToolsTests(unittest.TestCase):
    def run_setup(self, present, *, root=True, update_fails=False, policy=101,
                      install_fails=False, interrupt=False, replace_policy=False, publish_race=False):
        with tempfile.TemporaryDirectory() as tmp:
            root_dir = Path(tmp)
            log = root_dir / 'calls'
            sbin = root_dir / 'sbin'
            sbin.mkdir()
            policy_path = sbin / 'policy-rc.d'
            fixture_script = root_dir / 'prepare.sh'
            # Exercise the real shell lifecycle, redirecting only the privileged
            # directory into the fixture. No host policy or package manager access.
            fixture_script.write_text(SCRIPT.read_text().replace('/usr/sbin/', str(sbin) + '/')
                                                  .replace('/usr/lib/xorg/Xorg', str(root_dir / 'Xorg')))
            for tool in ('mkdir', 'rmdir', 'mktemp', 'chmod', 'ln', 'rm'):
                (root_dir / tool).symlink_to(shutil.which(tool))

            def stub(name, body='exit 0'):
                path = root_dir / name
                path.write_text('#!/bin/sh\n' + body + '\n')
                path.chmod(0o700)

            # Model GNU ln -T on macOS without changing the production script.
            (root_dir / 'ln').unlink()
            stub('ln', '[ "$1" != -T ] || shift; [ ! -d "$2" ] || exit 1; exec /bin/ln "$@"')
            for command in present:
                stub(command)
            if 'timeout' in present:
                stub('timeout', 'shift 2; exec "$@"')
            stub('id', f'echo {0 if root else 1000}')
            if policy is not None:
                stub('sbin/policy-rc.d', f'exit {policy}')
            original_policy = policy_path.read_bytes() if policy_path.exists() else None
            original_inode = policy_path.stat().st_ino if policy_path.exists() else None
            if publish_race:
                (root_dir / 'ln').unlink()
                stub('ln', 'printf "#!/bin/sh\\nexit 0\\n" > "$APT_TEST_POLICY"; exit 1')
            stub('apt-get', '''
                policy_status=0
                "$APT_TEST_POLICY" supervisor start || policy_status=$?
                [ "$policy_status" = 101 ] || exit 99
                printf '%s\n' "$*" >> "$APT_TEST_CALLS"
                if [ "$APT_TEST_REPLACE_POLICY" = 1 ]; then
                    "$APT_TEST_RM" "$APT_TEST_POLICY"
                    printf '# replacement policy\n' > "$APT_TEST_POLICY"
                    exit 1
                fi
                if [ "$APT_TEST_INTERRUPT" = 1 ]; then
                    kill -TERM "$PPID"
                    exit 1
                fi
                case " $* " in
                    *' update '*) [ "$APT_TEST_UPDATE_FAILS" = 0 ] ;;
                    *' install '*)
                        [ "$APT_TEST_INSTALL_FAILS" = 0 ] || exit 1
                        for package in "$@"; do
                            case "$package" in
                                iproute2) tool=ip ;;
                                x11-utils) tool=xdpyinfo ;;
                                x11-xserver-utils) tool=xrandr ;;
                                alsa-utils) tool=aplay ;;
                                python3) tool=python3 ;;
                                supervisor) tool='supervisord supervisorctl' ;;
                                xserver-xorg-core) tool=Xorg ;;
                                xauth) tool=xauth ;;
                                dbus-daemon) tool=dbus-run-session ;;
                                dbus-x11) tool=dbus-launch ;;
                                plasma-desktop) tool= ;;
                                plasma-workspace) tool='startplasma-x11 plasmashell' ;;
                                kwin-x11) tool=kwin_x11 ;;
                                libkf5config-bin) tool=kwriteconfig5 ;;
                                 pipewire) tool=pipewire ;;
                                 pipewire-pulse) tool=pipewire-pulse ;;
                                 wireplumber) tool=wireplumber ;;
                                 pulseaudio-utils) tool=pactl ;;
                                 passwd) tool=useradd ;;
                                 flatpak) tool=flatpak ;;
                                  gpg) tool=gpg ;;
                                   rclone) tool=rclone ;;
                                  xdg-utils) tool=xdg-mime ;;
                                  shared-mime-info) tool=update-mime-database ;;
                                  build-essential) tool='cc make ar' ;;
                                  curl) tool=curl ;;
                                  xz-utils) tool=xz ;;
                                *) continue ;;
                            esac
                            for executable in $tool; do
                                printf '#!/bin/sh\nexit 0\n' > "$PATH/$executable"
                                "$APT_TEST_CHMOD" 700 "$PATH/$executable"
                            done
                        done
                        ;;
                    *) exit 1 ;;
                esac
                ''')
            result = subprocess.run(
                ['/bin/sh', '-c', '. "$1"; prepare_native_tools', 'fixture', fixture_script],
                env={**os.environ, 'PATH': tmp, 'APT_TEST_CALLS': str(log),
                     'APT_TEST_UPDATE_FAILS': str(int(update_fails)),
                     'APT_TEST_POLICY': str(policy_path),
                     'APT_TEST_INSTALL_FAILS': str(int(install_fails)),
                     'APT_TEST_INTERRUPT': str(int(interrupt)),
                      'APT_TEST_REPLACE_POLICY': str(int(replace_policy)),
                      'APT_TEST_RM': shutil.which('rm'), 'APT_TEST_CHMOD': shutil.which('chmod')},
                check=not interrupt, text=True, capture_output=True, timeout=20,
            )
            self.assertFalse(list(sbin.glob('.noland-*')), 'temporary policy/lock leaked')
            if replace_policy:
                self.assertEqual(policy_path.read_text(), '# replacement policy\n')
            elif publish_race:
                self.assertEqual(policy_path.read_text(), '#!/bin/sh\nexit 0\n')
            elif original_policy is None:
                self.assertFalse(policy_path.exists(), 'temporary policy was not removed')
            else:
                self.assertEqual(policy_path.read_bytes(), original_policy)
                self.assertEqual(policy_path.stat().st_ino, original_inode)
            if interrupt:
                self.assertNotEqual(result.returncode, 0)
            return result.stdout.strip(), log.read_text().splitlines() if log.exists() else []

    def test_already_ready_skips_apt(self):
        self.assertEqual(self.run_setup(['python3', 'timeout', 'ip', 'xdpyinfo', 'xrandr', 'aplay'] + SESSION_TOOLS), ('pass', []))

    def test_only_missing_tools_installed_and_rechecked(self):
        status, calls = self.run_setup(['python3', 'timeout'])
        self.assertEqual(status, 'pass')
        self.assertEqual(len(calls), 2)
        self.assertTrue(calls[0].endswith(' update'))
        self.assertTrue(calls[1].endswith(' iproute2 x11-utils x11-xserver-utils alsa-utils supervisor xserver-xorg-core xauth dbus-daemon dbus-x11 plasma-desktop plasma-workspace kwin-x11 libkf5config-bin pipewire pipewire-pulse wireplumber pulseaudio-utils passwd flatpak ca-certificates gpg rclone xdg-utils shared-mime-info build-essential curl xz-utils'))
        self.assertNotIn('python3', calls[1])

    def test_missing_policy_is_temporarily_created_and_removed(self):
        status, calls = self.run_setup(['python3', 'timeout'], policy=None)
        self.assertEqual(status, 'pass')
        self.assertEqual(len(calls), 2)

    def test_permissive_existing_policy_is_preserved_and_blocks_apt(self):
        self.assertEqual(self.run_setup(['python3', 'timeout'], policy=0), ('not_detected', []))

    def test_temporary_policy_cleanup_on_failures_and_signal(self):
        for failure in ('update_fails', 'install_fails', 'interrupt'):
            with self.subTest(failure=failure):
                status, _ = self.run_setup(['python3', 'timeout'], policy=None, **{failure: True})
                self.assertNotEqual(status, 'pass')

    def test_cleanup_does_not_remove_replacement_policy(self):
        status, _ = self.run_setup(['python3', 'timeout'], policy=None, replace_policy=True)
        self.assertEqual(status, 'not_detected')

    def test_atomic_publish_never_overwrites_racing_policy(self):
        self.assertEqual(self.run_setup(['python3', 'timeout'], policy=None, publish_race=True),
                         ('not_detected', []))

    def test_update_failure_does_not_install(self):
        status, calls = self.run_setup(['python3', 'timeout'], update_fails=True)
        self.assertEqual(status, 'not_detected')
        self.assertEqual(len(calls), 1)
        self.assertTrue(calls[0].endswith(' update'))

    def test_non_root_or_missing_deadline_does_not_run_apt(self):
        self.assertEqual(self.run_setup(['python3', 'timeout'], root=False), ('not_detected', []))
        self.assertEqual(self.run_setup(['python3']), ('not_detected', []))


if __name__ == '__main__':
    unittest.main()
