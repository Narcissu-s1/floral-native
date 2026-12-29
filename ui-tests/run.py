# -*- coding: utf-8 -*-
"""花笺原生交互验收工具入口。

直接运行：
    python ui-tests/run.py --list
    python ui-tests/run.py --self-test
    python ui-tests/run.py --exe <floral-native.exe 路径> --scenario main_write
"""

from __future__ import annotations

import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

from harness.cli import main  # noqa: E402

if __name__ == "__main__":
    sys.exit(main())
