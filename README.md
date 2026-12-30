# AppOpt 线程优化

Magisk / KernelSU 线程优化模块（WebUI）。

感谢酷安大佬 AshesintodeAth 的想法和功能参考：SCX / CPUSET / NORMAL 绑核模式与 FAS 帧率感知调度的想法均受其启发，本模块为自有实现。

## 功能

- 按规则库给应用线程绑核：游戏关键线程独占强核、日常线程静态分配，内置 7000+ 条应用规则
- 三种绑核模式：CPUSET（默认，独占隔离）/ SCX / NORMAL，支持线程独占核心、隔离保留核与临时提权（nice/RT），内核 5.10+
- FAS 帧率感知调度：游戏前台按帧信号分簇设频率上限，稳帧降频省电、掉帧升频保流畅，目标帧率自动/60/90/120/144/165/185，默认关
- 线程调度优化：重要性排序选举、集群选核、单/双重负载区分、周期 RT 额度与 RT 分级
- 风驰适配：系统游戏调度接管时自动让路，温控压频只读提示
- 规则库加密与脚本混淆，提高复制二改门槛
- 进程管理：oiface、Joyose、高通中断均衡、防杀 ksud、清理云控等开关
- WebUI：主页 / 线程 / 进程 / 功能 / 墓碑 / 主题 / 关于，规则可视化编辑
- 墓碑：后台缓存应用冻结（cgroup v2 / freezer组优先、信号兜底），白名单.txt 配置，关闭恢复系统默认
- 默认 / 日用两种模式，熄屏自动节流

## 下载

最新版见 [Releases](https://github.com/jixin890/AppOpt/releases)，更新日志见 [AdaptationListlog.md](AdaptationListlog.md)。

## 安装

Magisk / KernelSU / APatch 刷入 zip，安装时音量键选择默认 / 日用模式，重启后在模块 WebUI 里调整。

## 作者

Suto & Jixin
