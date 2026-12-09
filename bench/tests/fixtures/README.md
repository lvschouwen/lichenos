`kcold-small.blob` is a KCOLD blob written by `tools/kcold_pack.py` (`build_blob`): body = bytes 0..255 twice (512 bytes),
entries 0, 2 and 0x10. The bench's `bundle::check_blob` mirror is tested against it (#802), so a change to the packer's
format fails the bench host tests. Regenerate from the repository root:

    python3 -c "import sys; sys.path.insert(0, 'tools'); import kcold_pack as k; open('bench/tests/fixtures/kcold-small.blob', 'wb').write(k.build_blob(bytes(range(256)) * 2, [0, 2, 0x10]))"
