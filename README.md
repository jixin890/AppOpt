# AppOpt 线程优化

Magisk / KernelSU 线程优化模块（WebUI）。

## 功能

- 按规则库给应用线程绑核：游戏关键线程独占强核、日常线程静态分配
- 动态负载：按线程负载动态排核，游戏关键线程前台锁定强核防迁移掉帧
- 进程管理：oiface、Joyose、高通中断均衡、防杀 ksud、清理云控等开关
- WebUI：主页 / 线程 / 进程 / 功能 / 主题 / 关于，规则可视化编辑
- 默认 / 日用两种模式，熄屏自动节流

## 下载

最新版见 [modules/](modules/) 目录，更新日志见 [AdaptationListlog.md](AdaptationListlog.md)。

## 安装

Magisk / KernelSU / APatch 刷入 zip，安装时音量键选择默认 / 日用模式，重启后在模块 WebUI 里调整。

## 作者

Suto & Jixin
