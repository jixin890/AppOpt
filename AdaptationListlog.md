## v256（2027-01-02，切回旧 WebUI+Joyose/卡桌面/游戏绑核修复，1,447,132 B，MD5 e18098321dbd2748eceedd24723b8924）

- 修游戏线程启动期未绑（无畏契约/异人之下全 0-7）：FORK 事件不再丢弃、子线程立即跟踪绑核，改名包名回退读 cmdline，游戏启动后 3/10 秒延迟重扫补绑（10 秒补绑此前因去重判定恒真从未入队、到期重扫会被运行中扫描吞掉，一并修）；内核态 EXEC/子线程白名单命中即占位跟踪防改名被过滤，改名识别失败不销毁已有绑定/占位；QoS 钳制单独成态不记假已应用、周期重试真绑，已绑跳过前回读实际亲和性自愈，事件队列限流；升级合并包内新增规则、gamelist 前缀匹配、config_file 缺失回退 applist.conf 不再空规则运行；补无畏契约 ShaderCompile/NDK MediaCodec 与异人之下 UnityMain/UnityGfxDeviceW/UnityChoreograp/crivpd_server 线程规则；eBPF 内核态已重编（opt-level 改 1，新版 bpf-linker 不再支持 Os）
- 切回旧 WebUI 并修复相关功能：版本号统一 v256、Joyose 未知不再误报检测失败、开关点击处理中/失败回滚、状态探测合并；开关按实际生效提示（已保存尚未生效与未保存区分、unsupported 小写码识别）、supported/visible/script_ok 接入（不支持禁用开关、显隐先于探测失败）、ksud unknown 与 irq 服务名如实显示、全局开关锁+复核序号防回弹、连接三态与初始检测中标签
- 云控部分失败逐项透出：成功/失败/跳过分开计数与图标，不再丢弃逐项结果；主页 status/features/shell 并行探测、features 失败降级不拖垮主页、超时统一 35 秒
- 导入备份校验对齐：整数间隔、daily 归一 asoul、未知设置项报错、reload 超时与未应用字段提示；规则改名先加后删、回滚失败透出、应用名传回守护
- 修 Joyose 开不起来（dumpsys_unknown）：dumpsys 全文含错误词误判探测失败，改有包头不误判、探测未知回退读禁用落盘、开关以 pm 输出为准不再拦截
- 修解锁息屏延迟/重启卡桌面：小米桌面与系统界面主线程/Binder 放宽 p+hp、包级全核（覆盖升级同步迁移旧配置）；开机等 boot_completed（最长约 120 秒）再启动守护，不再开机中绑桌面线程；Joyose 开机 apply 延迟加大
- 修安装卡在立即启动：启动轮询上限收紧、8889 归属检查删全表 fd 扫描（部分机型极慢假死）
- 守护审计修复：移组逃逸不再丢系统 cpuset 组 QoS（后台线程不拉根组抢核）、周期扫描/eBPF 事件风暴收敛、feature apply 重试退避（cargo test 26 passed）
- 脚本审计修复：service 锁释放双持锁、看护子进程残留、锁/超时/假成功收口（五脚本 sh -n 过）
- 仅 arm64/x86_64；三绑核模式未搬；未发布，待真机验证
