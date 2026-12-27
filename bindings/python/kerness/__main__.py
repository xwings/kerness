"""The ``kerness`` command: ``python -m kerness``, and the script pip installs.

All of it is Rust. This hands the arguments over and the exit code back.
"""

from __future__ import annotations

import signal
import sys

from kerness import _core

__all__ = ["main"]


def main() -> int:
    """Run the command line, and return its exit code."""
    # Python would make a note of Ctrl-C and come back to it after the command,
    # which may be waiting for somebody at the terminal.
    signal.signal(signal.SIGINT, signal.SIG_DFL)
    return _core.cli_main(sys.argv[1:])


if __name__ == "__main__":
    sys.exit(main())
