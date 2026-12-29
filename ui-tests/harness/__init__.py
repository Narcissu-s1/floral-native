"""花笺原生程序黑盒交互验收工具包。

本包只依赖 Python 标准库与 Windows 系统 DLL（通过 ctypes 调用），
不依赖第三方库，不访问个人数据目录，不修改被测程序源码或配置。
"""

__all__ = ["win32", "workspace", "driver", "scenarios", "report", "cli"]
