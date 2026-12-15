"""Start Live Translate without a console window (pythonw run.pyw)."""

import os
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))

from livetranslate.app import main  # noqa: E402

sys.exit(main())
