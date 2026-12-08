"""Default app repository setup; no network, Flatpak or remote mutation."""
import importlib.util
from pathlib import Path
import unittest
from types import SimpleNamespace
from unittest.mock import call, patch

SPEC = importlib.util.spec_from_file_location('default_apps', Path(__file__).with_name('install-default-apps.py'))
apps = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(apps)


class BottlesRemoteTests(unittest.TestCase):
    def test_remote_add_uses_supported_options_and_revalidates_trust_before_install(self):
        order = []

        def state(key, allow_missing=False):
            order.append(('trust', allow_missing))
            self.assertEqual(key, 'verified-key-identities')
            return not allow_missing

        def run(args, *rest, **kwargs):
            order.append(tuple(args))
            return 0, b'', b''

        with patch.object(apps.os, 'access', return_value=True), \
                patch.object(apps, 'official_key', return_value=b'official-key'), \
                patch.object(apps, 'fingerprints', return_value='verified-key-identities'), \
                patch.object(apps, 'remote_state', side_effect=state), \
                patch.object(apps, 'run', side_effect=run) as command, \
                patch.object(apps, 'verified', return_value=True), \
                patch.object(apps, 'launcher') as launcher:
            apps.install_bottles()
        self.assertEqual(command.call_args_list[0], call(
            ['/usr/bin/flatpak', 'remote-add', '--user', '--from', 'flathub', apps.REPO_URL], 60))
        self.assertEqual(order[:4], [
            ('trust', True),
            ('/usr/bin/flatpak', 'remote-add', '--user', '--from', 'flathub', apps.REPO_URL),
            ('trust', False),
            ('/usr/bin/python3', '-I', '-B', apps.RUNTIME, 'bottles-install'),
        ])
        launcher.assert_called_once_with('noland-proot-bottles', 'Bottles', 'bottles')

    def test_remote_add_failure_never_installs_bottles_or_disables_signatures(self):
        with patch.object(apps.os, 'access', return_value=True), \
                patch.object(apps, 'official_key', return_value=b'official-key'), \
                patch.object(apps, 'fingerprints', return_value='verified-key-identities'), \
                patch.object(apps, 'remote_state', return_value=False), \
                patch.object(apps, 'run', return_value=(1, b'', b'failure')) as command, \
                patch.object(apps, 'launcher') as launcher:
            with self.assertRaisesRegex(apps.Failure, '^remote_add_failed$'):
                apps.install_bottles()
        self.assertEqual(command.call_count, 1)
        self.assertNotIn('--no-gpg-verify', command.call_args.args[0])
        launcher.assert_not_called()

    def test_existing_verified_remote_is_not_readded(self):
        with patch.object(apps.os, 'access', return_value=True), \
                patch.object(apps, 'official_key', return_value=b'official-key'), \
                patch.object(apps, 'fingerprints', return_value='verified-key-identities'), \
                patch.object(apps, 'remote_state', return_value=True), \
                patch.object(apps, 'run', return_value=(0, b'', b'')) as command, \
                patch.object(apps, 'verified', return_value=True), \
                patch.object(apps, 'launcher'):
            apps.install_bottles()
        self.assertTrue(all('remote-add' not in invocation.args[0] for invocation in command.call_args_list))


class SteamProvisioningTests(unittest.TestCase):
    def test_verified_steam_skips_apt_update_and_install(self):
        with patch.object(apps.os, 'uname', return_value=SimpleNamespace(machine='x86_64')), \
                patch.object(apps, 'directory', return_value=123), \
                patch.object(apps.os, 'close'), \
                patch.object(apps, 'read_at', side_effect=[
                    b'ID=ubuntu\nVERSION_CODENAME=noble\n', b'official-keyring']), \
                patch.object(apps, 'run', return_value=(0, b'amd64\n', b'')) as command, \
                patch.object(apps, 'steam_is_current', return_value=True) as check, \
                patch.object(apps, 'service_policy') as policy:
            apps.install_steam_apt()
        check.assert_called_once_with(apps.steam_packages('noble'), 'noble')
        policy.assert_not_called()
        self.assertEqual(command.call_count, 1)
        self.assertNotIn('apt-get', str(command.call_args_list))

    def test_steam_precheck_checks_dependencies_and_rejects_modified_launcher(self):
        def run(args, **kwargs):
            if '--print-foreign-architectures' in args:
                return 0, b'i386\n', b''
            if args[0] == '/usr/bin/dpkg-query':
                return 0, b'install ok installed\n', b''
            return 0, b'', b''

        with patch.object(apps, 'run', side_effect=run), \
                patch.object(apps, 'directory', return_value=123), \
                patch.object(apps.os, 'close'), \
                patch.object(apps, 'read_at', return_value=b'fixed launcher'), \
                patch.object(apps.os, 'access', return_value=True):
            self.assertTrue(apps.steam_is_current(apps.steam_packages('noble'), 'noble'))
        with patch.object(apps, 'run', return_value=(1, b'', b'')):
            self.assertFalse(apps.steam_is_current(apps.steam_packages('noble'), 'noble'))
        def modified(args, **kwargs):
            if '--verify' in args:
                return 1, b'??5?????? /usr/games/steam\n', b''
            return run(args, **kwargs)
        with patch.object(apps, 'run', side_effect=modified):
            with self.assertRaisesRegex(apps.Failure, 'steam_package_modified'):
                apps.steam_is_current(apps.steam_packages('noble'), 'noble')

    def test_automatic_provisioning_only_installs_steam_even_if_bottles_is_unavailable(self):
        for failure in (None, apps.Failure('apt_install'), OSError('fixture')):
            with self.subTest(failure=failure), \
                    patch.object(apps, 'validate', return_value='managed-user'), \
                    patch.object(apps.os, 'uname', return_value=SimpleNamespace(machine='x86_64')), \
                    patch.object(apps, 'install_steam_apt', side_effect=failure) as steam, \
                    patch.object(apps, 'become_user') as become, \
                    patch.object(apps, 'run', return_value=(0, b'', b'')), \
                    patch.object(apps, 'launcher') as launcher, \
                    patch.object(apps, 'record') as record, \
                    patch.object(apps, 'refresh_menu', return_value=True), \
                    patch.object(apps, 'install_bottles', side_effect=AssertionError('must not install Bottles')) as bottles, \
                    patch.object(apps, 'official_key', side_effect=AssertionError('must not contact Flathub')) as key:
                result = apps.install()
                steam.assert_called_once()
                become.assert_called_once_with('managed-user')
                bottles.assert_not_called()
                key.assert_not_called()
                self.assertTrue(all(invocation.args[0] != 'bottles' for invocation in record.call_args_list))
                if failure is None:
                    self.assertEqual(result, 'started')
                    launcher.assert_called_once_with('noland-proot-steam', 'Steam', 'steam')
                else:
                    self.assertEqual(result, 'apt_install' if isinstance(failure, apps.Failure) else 'app_error')
                    launcher.assert_not_called()

    def test_steam_menu_failure_is_not_reported_as_partial_bottles_installation(self):
        with patch.object(apps, 'validate', return_value='managed-user'), \
                patch.object(apps.os, 'uname', return_value=SimpleNamespace(machine='x86_64')), \
                patch.object(apps, 'install_steam_apt'), \
                patch.object(apps, 'become_user'), \
                patch.object(apps, 'run', return_value=(0, b'', b'')), \
                patch.object(apps, 'launcher'), \
                patch.object(apps, 'record'), \
                patch.object(apps, 'refresh_menu', return_value=False), \
                patch.object(apps, 'install_bottles') as bottles:
            self.assertEqual(apps.install(), 'menu_refresh_failed')
        bottles.assert_not_called()


if __name__ == '__main__':
    unittest.main()
