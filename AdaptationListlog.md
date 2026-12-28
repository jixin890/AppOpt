## v242（2026-12-27，修复游戏动态排核迁移掉帧 + 全量查 bug + 简化模块文件）

- 修复游戏里小掉帧（守护进程 1.7.5，四架构重编）：负载动态排核此前迁移太勤，游戏主线程十几秒来回换核、缓存变冷掉帧。现游戏关键线程（GameThread/UnityMain/RenderThread/RHIThread/Thread-0/UnityGfx）前台占上强核后锁定，不被抢、不晋升、不降级，切后台立即释放、负载持续极低约 30 秒才释放；游戏内其它线程驻留 6→15 秒、迁移冷却 5→15 秒、抢核门槛提高到超持有者 2.0 倍+15 个百分点且连续 3 轮，且不降级迁移到更弱单核（被抢回静态掩码）。日常应用参数不变（占位 20%、释放 10%×3、驻留 6 秒、冷却 5 秒、持续 3 秒、抢核 1.5 倍+10 个百分点连续 2 轮），和平精英三线程独占不变
- 全量查 bug：审计守护进程、脚本、WebUI、安装/卸载与动态排核新逻辑，修复守护进程两处编译警告（误导缩进、未用参数）；脚本语法、WebUI JS/CSS/ID、动态排核用例（游戏锁定/切后台释放/日常不变）检查通过
- 简化模块文件：删除非运行必需的包内 OPTIMIZATION_NOTES.md、Scripts/ebpf_check.sh（WebUI eBPF 卡片早已移除，只剩安装时打印）与 Flags 占位文件，安装不再打印 eBPF 检测；规则库、WebUI、四架构二进制不变
- 安装后文件再简化：装完自动删除运行时用不上的 LICENSE、本地 update.json 模板（管理器按 module.prop 的 updateJson 远程拉取）、仅安装期被 customize 引用的 Scripts/util_func.sh 与 Scripts/Asoulpackage.sh 及 customize.sh 本身；四架构 bin 此前已在安装时删除、只留本机架构守护进程。安装后目录只剩守护进程、运行脚本（service/action/uninstall/control）、WebUI、规则库与设置，覆盖升级时新包重新带齐、流程不受影响
- 升级补齐备份后缀为 .bak242；规则库不变
- 版本：module.prop、update.json 同步为 242，zipUrl 指向 AppOpt_Jixin_242.zip。本包仍不含用户自做的 227 模块内版本检查，发布前须由用户合并那部分。
