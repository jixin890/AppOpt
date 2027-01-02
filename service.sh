#!/system/bin/sh
# service.sh - 开机启动入口（v254 修守护未运行）
# 1. 模块目录有 disable 文件时不启动，并停掉已运行的守护
# 2. mkdir 原子锁串行化启动决策 + pid 文件 + /proc 身份扫描，防双守护
# 3. 守护输出落盘 AppOpt.log：重启后自动清理一遍，
#    另有轻量看护定期检查：超限原地保留尾部截断，每日定期清理日志，
#    守护死了自动拉起（退避防崩溃循环）
# 注：原版末尾把 core_ctl/min_cpus 拉满到 max_cpus 的整段已删除，
#     不再改动系统 CPU 热插拔下限。
export PATH="${PATH}:/data/adb/magisk:/data/adb/ksu/bin:/data/adb/ap/bin"
case "$0" in
	*/*) MODDIR="${0%/*}" ;;
	*) MODDIR="$(pwd 2>/dev/null)" ;;
esac
case "$MODDIR" in
	/*) ;;
	*) MODDIR="$(cd "$MODDIR" 2>/dev/null && pwd)" ;;
esac
# MODDIR 校验 module.prop id，相对路径误调用不写错目录
if ! grep -q '^id=AppOpt_Jixin[[:space:]]*$' "${MODDIR}/module.prop" 2>/dev/null; then
	MODDIR="/data/adb/modules/AppOpt_Jixin"
fi

mkdir -p "${MODDIR}/runtime" 2>/dev/null
chmod 700 "${MODDIR}/runtime" 2>/dev/null
PID_FILE="${MODDIR}/runtime/AppOpt.pid"
LOG_FILE="${MODDIR}/AppOpt.log"
LOCK_DIR="${MODDIR}/runtime/.service.lock"
TRIM_PID_FILE="${MODDIR}/runtime/.logtrim.pid"
DAEMON_BIN="${MODDIR}/AppOpt"
EBPF_BIN="${MODDIR}/AppOpt-ebpf"

# 日志上限与截断检查间隔（字节/秒），可用环境变量覆盖便于测试
LOG_MAX="${APPOPT_LOG_MAX:-1048576}"
case "$LOG_MAX" in ''|*[!0-9]*) LOG_MAX=1048576 ;; esac
LOG_INTERVAL="${APPOPT_LOG_INTERVAL:-3600}"
case "$LOG_INTERVAL" in ''|*[!0-9]*|0) LOG_INTERVAL=3600 ;; esac
# 日志定期清理间隔（秒，默认每日一次清空 AppOpt.log 与轮转日志）
LOG_CLEAR_INTERVAL="${APPOPT_LOG_CLEAR_INTERVAL:-86400}"
case "$LOG_CLEAR_INTERVAL" in ''|*[!0-9]*|0) LOG_CLEAR_INTERVAL=86400 ;; esac

log_msg() {
	echo "[$(date '+%Y-%m-%d %H:%M:%S' 2>/dev/null)] service: $*" >> "$LOG_FILE" 2>/dev/null
	chmod 600 "$LOG_FILE" 2>/dev/null
}
# getprop 卡住（属性服务异常）不能让开机启动/看护无限等
getprop_bounded() {
	if command -v timeout >/dev/null 2>&1; then
		timeout -k 1 2 getprop "$1" 2>/dev/null
	else
		getprop "$1" 2>/dev/null
	fi
}
proc_is_zombie() {
	_st=""; IFS= read -r _st < "/proc/$1/stat" 2>/dev/null || return 1
	_rest="${_st##*) }"
	[ "${_rest%% *}" = "Z" ]
}
pid_gone() { [ ! -d "/proc/$1" ] || proc_is_zombie "$1"; }

proc_starttime_of() {
	_st=""; IFS= read -r _st < "/proc/$1/stat" 2>/dev/null || { echo ""; return; }
	_rest="${_st##*) }"; _n=0
	for _f in $_rest; do _n=$((_n+1)); [ "$_n" = "20" ] && { echo "$_f"; return; }; done
	echo ""
}
lock_owner_alive() {
	# $1=owner串 pid 或 pid-starttime；pid 复用（starttime 不符）视为已死
	_lpid="${1%%-*}"; _lstart=""
	case "$1" in *-*) _lstart="${1#*-}" ;; esac
	case "$_lpid" in ''|*[!0-9]*) return 1 ;; esac
	pid_gone "$_lpid" && return 1
	[ -z "$_lstart" ] && return 0
	[ "$(proc_starttime_of "$_lpid")" = "$_lstart" ]
}


# 有界读取 cmdline：目标进程在打开后退出的竞态可能让读取卡死，
# 用 timeout 管辖打开+读取（路径作参数传内层 sh）；无 timeout 时回退原读法。
# 结果入 CMD_LINE（以空格分隔），避免 $() 嵌套。
CMD_LINE=""
_CMDLINE_TIMEOUT=""
cmdline_of() {
	CMD_LINE=""
	[ -n "$1" ] && [ -r "$1" ] || return 1
	if [ -z "$_CMDLINE_TIMEOUT" ]; then
		if command -v timeout >/dev/null 2>&1; then _CMDLINE_TIMEOUT=1; else _CMDLINE_TIMEOUT=0; fi
	fi
	if [ "$_CMDLINE_TIMEOUT" = "1" ]; then
		CMD_LINE="$(timeout -k 1 1 sh -c 'tr "\0" " " < "$1"' _ "$1" 2>/dev/null)"
	else
		CMD_LINE="$(tr '\0' ' ' < "$1" 2>/dev/null)"
	fi
}

# 身份校验：pid 必须是本模块目录下指定二进制的进程。
# exe 指向该路径，或 cmdline 前两个参数之一等于该路径（后者兼容
# 解释器启动的形态），才算自家进程，避免误认/误杀同名进程。
is_our_pid() {
	_pid="$1"
	_bin="$2"
	case "$_pid" in ''|*[!0-9]*) return 1 ;; esac
	[ -d "/proc/${_pid}" ] || return 1
	proc_is_zombie "$_pid" && return 1
	_exe="$(readlink "/proc/${_pid}/exe" 2>/dev/null)"
	_exe="${_exe% (deleted)}"
	[ "$_exe" = "$_bin" ] && return 0
	cmdline_of "/proc/${_pid}/cmdline" || return 1
	# shellcheck disable=SC2086
	set -- $CMD_LINE
	[ "${1:-}" = "$_bin" ] || [ "${2:-}" = "$_bin" ]
}

# 找自家守护 pid：先看 pid 文件，再全表扫描（comm 预过滤后做身份校验，
# pid 文件丢失时也能认出已运行的守护，不重复启动）。找到时输出 pid。
find_daemon() {
	if [ -f "$PID_FILE" ]; then
		_pid="$(cat "$PID_FILE" 2>/dev/null)"
		if is_our_pid "$_pid" "$DAEMON_BIN"; then
			echo "$_pid"
			return 0
		fi
	fi
	for _d in /proc/[0-9]*; do
		[ -d "$_d" ] || continue
		_comm="$(cat "${_d}/comm" 2>/dev/null)"
		[ "$_comm" = "AppOpt" ] || continue
		_pid="${_d#/proc/}"
		if is_our_pid "$_pid" "$DAEMON_BIN"; then
			echo "$_pid"
			return 0
		fi
	done
	return 1
}

# 停日志/看护守护：pid 文件为 pid 或 pid-starttime，starttime
# 不符（pid 复用）不杀；无 starttime 时回退 cmdline 含本路径才杀。
# TERM 后必须等它真退出（其 trap 会连带杀 sleep/拉起中的 service
# 子进程），超时 KILL 复验身份；只发 TERM 不等，卸载/安装随后
# 停守护时看护子进程可能把守护拉回来。看护自己拉起的 service
# 调用本函数时不杀祖先看护（否则看护 trap 反杀正在停守护的
# 本进程），看护在 service 返回后自查 disable/remove 退出。
stop_trimmer() {
	[ -f "$TRIM_PID_FILE" ] || return 0
	_owner="$(cat "$TRIM_PID_FILE" 2>/dev/null)"
	_pid="${_owner%%-*}"
	case "$_pid" in ''|*[!0-9]*) rm -f "$TRIM_PID_FILE"; return 0 ;; esac
	[ "$_pid" = "${APPOPT_KEEPER_PID:-}" ] && return 0
	if pid_gone "$_pid"; then rm -f "$TRIM_PID_FILE"; return 0; fi
	case "$_owner" in
		*-*)
			lock_owner_alive "$_owner" || { rm -f "$TRIM_PID_FILE"; return 0; }
			;;
		*)
			cmdline_of "/proc/${_pid}/cmdline"
			case "$CMD_LINE" in
				*"${MODDIR}/service.sh"*) ;;
				*) return 0 ;;
			esac
			_owner="${_pid}-$(proc_starttime_of "$_pid")"
			;;
	esac
	kill "$_pid" 2>/dev/null
	_i=0
	while [ "$_i" -lt 15 ] && ! pid_gone "$_pid"; do sleep 0.2; _i=$((_i + 1)); done
	if ! pid_gone "$_pid" && lock_owner_alive "$_owner"; then
		kill -9 "$_pid" 2>/dev/null
		_i=0
		while [ "$_i" -lt 10 ] && ! pid_gone "$_pid"; do sleep 0.2; _i=$((_i + 1)); done
	fi
	if pid_gone "$_pid"; then rm -f "$TRIM_PID_FILE"; return 0; fi
	log_msg "看护进程未能退出 pid=${_pid}"
	return 1
}

# 停守护：主进程 + eBPF 辅助进程，均经身份校验；先 TERM，超时再 KILL
stop_daemon() {
	# 收集全部自家主守护+eBPF（双守护时停干净）
	_targets=""
	for _d in /proc/[0-9]*; do
		[ -d "$_d" ] || continue
		_comm="$(cat "${_d}/comm" 2>/dev/null)"
		case "$_comm" in
			AppOpt) _bin="$DAEMON_BIN" ;;
			AppOpt-ebpf) _bin="$EBPF_BIN" ;;
			*) continue ;;
		esac
		_pid="${_d#/proc/}"
		if is_our_pid "$_pid" "$_bin"; then
			_targets="${_targets} ${_pid}"
		fi
	done
	_pid="$(find_daemon)"
	case " ${_targets} " in *" ${_pid} "*) ;; *) [ -n "$_pid" ] && _targets="${_targets} ${_pid}" ;; esac
	for _pid in $_targets; do
		kill "$_pid" 2>/dev/null
	done
	_i=0
	while [ "$_i" -lt 15 ]; do
		_alive=""
		for _pid in $_targets; do
			pid_gone "$_pid" || _alive="${_alive} ${_pid}"
		done
		[ -z "$_alive" ] && break
		sleep 0.2
		_i=$((_i + 1))
	done
	for _pid in $_targets; do
		if ! pid_gone "$_pid" && { is_our_pid "$_pid" "$DAEMON_BIN" || is_our_pid "$_pid" "$EBPF_BIN"; }; then
			kill -9 "$_pid" 2>/dev/null
		fi
	done
	# KILL 后验尸：D 状态/僵尸父进程未收时不能假报已停，随后又拉
	# 新守护成双守护。仍活着如实返回失败（pid 文件保留供排查）。
	_i=0
	while [ "$_i" -lt 10 ]; do
		_alive=""
		for _pid in $_targets; do
			if ! pid_gone "$_pid" && { is_our_pid "$_pid" "$DAEMON_BIN" || is_our_pid "$_pid" "$EBPF_BIN"; }; then
				_alive="${_alive} ${_pid}"
			fi
		done
		[ -z "$_alive" ] && break
		sleep 0.2
		_i=$((_i + 1))
	done
	stop_trimmer
	_trim_rc=$?
	if [ -n "$_alive" ]; then
		log_msg "守护未能退出 pid=${_alive}"
		return 1
	fi
	rm -f "$PID_FILE"
	[ "$_trim_rc" = "0" ]
}

# 单实例锁：mkdir 原子创建；持有者已死或锁内无 pid 超时则夺锁（防残留死锁）
# 夺残留锁：mv 原子搬走（多等待者只有一个成功），旧版 rm -rf
# 竞态下会删掉别人刚建的新锁致双持锁。搬走后复查 owner，
# 若此刻活着（夺到了新锁）尽量放回并放弃夺锁。
steal_lock() {
	_trash="${LOCK_DIR}.steal.$$"
	rm -rf "$_trash" 2>/dev/null
	mv "$LOCK_DIR" "$_trash" 2>/dev/null || return 1
	_towner="$(cat "${_trash}/pid" 2>/dev/null)"
	case "$_towner" in
		''|*[!0-9-]*) ;;
		*)
			if lock_owner_alive "$_towner"; then
				[ -d "$LOCK_DIR" ] || mv "$_trash" "$LOCK_DIR" 2>/dev/null
				rm -rf "$_trash" 2>/dev/null
				return 1
			fi
			;;
	esac
	rm -rf "$_trash" 2>/dev/null
	return 0
}
# 建锁后写 owner 并回读校验：夺锁竞态下 owner 文件可能被
# 另一方改写，回读不符说明没真正持锁，必须重试不能进临界区
LOCK_HELD=0
MY_LOCK_OWNER=""
lock_try_create() {
	mkdir "$LOCK_DIR" 2>/dev/null || return 1
	MY_LOCK_OWNER="$$-$(proc_starttime_of $$)"
	if ! echo "$MY_LOCK_OWNER" > "${LOCK_DIR}/pid" 2>/dev/null; then
		rmdir "$LOCK_DIR" 2>/dev/null
		return 1
	fi
	if [ "$(cat "${LOCK_DIR}/pid" 2>/dev/null)" != "$MY_LOCK_OWNER" ]; then
		# owner 已被改写说明锁已被夺/重建，不能删别人的锁
		return 1
	fi
	return 0
}
acquire_lock() {
	# 细粒度等待：持有者正常占锁 1-3 秒，禁用停守护最长约 7 秒，
	# 最多等约 12 秒；旧上限 5 秒会在合法停守护期间假报锁超时
	_tries=0
	while :; do
		if lock_try_create; then LOCK_HELD=1; return 0; fi
		_owner="$(cat "${LOCK_DIR}/pid" 2>/dev/null)"
		case "$_owner" in
			''|*[!0-9-]*)
				[ "$_tries" -ge 5 ] && steal_lock
				;;
			*)
				lock_owner_alive "$_owner" || steal_lock
				;;
		esac
		_tries=$((_tries + 1))
		if [ "$_tries" -ge 60 ]; then
			log_msg "等待单实例锁超时（持有者 pid=${_owner}），放弃本次启动"
			return 1
		fi
		sleep 0.2
	done
}

release_lock() {
	# 只释放自己真持有的锁。旧版无条件 mv 搬走锁目录再验 owner：
	# 未持锁就退出（等开机/禁用路径 trap）或重复释放时，会搬走
	# 别人刚建的新锁，恢复失败即把原持有者锁弄丢致双持锁。
	# 持锁期间 owner=自己且存活，无人能合法夺锁，验 owner 后
	# 删 pid+rmdir 即可；rmdir 失败说明目录已被动过，留给夺锁逻辑。
	[ "$LOCK_HELD" = "1" ] || return 0
	LOCK_HELD=0
	[ "$(cat "${LOCK_DIR}/pid" 2>/dev/null)" = "$MY_LOCK_OWNER" ] || return 0
	rm -f "${LOCK_DIR}/pid" 2>/dev/null
	rmdir "$LOCK_DIR" 2>/dev/null
}
trap release_lock EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

# 8889 归属检查：LISTEN socket 的 inode 与进程 fd 比对。
# 输出 ours=守护在监听 / other:<pid>=他人占用 / none=无人监听。
# 旧版只 grep 端口在监听，他人占 8889 也误报 Web 正常，
# 守护活着但 Web 线程死了则永远无人发现。
web_listen_state() {
	_want_pid="$1"
	_inodes="$(awk '$2 ~ /:22B9$/ && $4 == "0A" { print $10 }' /proc/net/tcp /proc/net/tcp6 2>/dev/null)"
	[ -n "$_inodes" ] || { echo "none"; return; }
	for _ino in $_inodes; do
		for _fd in "/proc/${_want_pid}/fd/"*; do
			[ "$(readlink "$_fd" 2>/dev/null)" = "socket:[${_ino}]" ] && { echo "ours"; return; }
		done
	done
	# 不全表扫 fd 找占用者：逐进程 readlink 部分机型极慢，安装/看护假死
	echo "other:unknown"
}

# 日志+看护守护（v254 修守护未运行）：原日志守护发现守护消失就
# 自行退出，守护被杀/崩溃后无人拉起，WebUI 恒报 8889 无响应。
# 现每 10 秒查守护存活，死了自动经 service.sh 拉起（退避防崩溃
# 循环刷日志：连续失败间隔 10→30→60→120 秒封顶，稳定运行
# 5 分钟后计数清零）；日志每小时截断/每日清理逻辑不变。
# 模块被禁用/待卸载时自行退出，不拉起。
ensure_trimmer() {
	if [ -f "$TRIM_PID_FILE" ]; then
		_owner="$(cat "$TRIM_PID_FILE" 2>/dev/null)"
		# pid-starttime 身份对上即看护在跑（子 shell cmdline 形态
		# 不可靠，不再只认 cmdline，防重复拉起第二个看护）
		if lock_owner_alive "$_owner"; then
			case "$_owner" in
				*-*) return 0 ;;
				*)
					cmdline_of "/proc/${_owner}/cmdline"
					case "$CMD_LINE" in
						*"${MODDIR}/service.sh"*) return 0 ;;
					esac
					;;
			esac
		fi
	fi
	(
		trap - EXIT
		_child=""
		_self_pid=""
		# 被杀时连带杀当前子进程（sleep 或拉起中的 service.sh）：
		# 只杀看护 shell 会留孤儿 service，卸载/覆盖安装停完守护后
		# 它又把守护拉回来。wait 被信号打断后 trap 执行。
		trap '[ -n "$_child" ] && kill "$_child" 2>/dev/null; [ -n "$_child" ] && wait "$_child" 2>/dev/null; exit 143' TERM INT
		trap '' HUP
		# 写自己真实 pid-starttime（子 shell $$ 是父 pid，从 stat 读）
		_self=""; IFS= read -r _self < /proc/self/stat 2>/dev/null
		_self_pid="${_self%% *}"
		case "$_self_pid" in
			''|*[!0-9]*) ;;
			*) echo "${_self_pid}-$(proc_starttime_of "$_self_pid")" > "$TRIM_PID_FILE" 2>/dev/null ;;
		esac
		_chunk=10
		[ "$LOG_INTERVAL" -lt 10 ] && _chunk="$LOG_INTERVAL"
		[ "$LOG_CLEAR_INTERVAL" -lt "$_chunk" ] && _chunk="$LOG_CLEAR_INTERVAL"
		_elapsed=0
		_clear_elapsed=0
		_dead_fails=0
		_dead_wait=0
		_alive_streak=0
		_web_bad=0
		_web_cooldown=0
		while :; do
			sleep "$_chunk" &
			_child=$!
			wait "$_child" 2>/dev/null
			_child=""
			{ [ -e "${MODDIR}/disable" ] || [ -e "${MODDIR}/remove" ]; } && break
			_pid="$(cat "$PID_FILE" 2>/dev/null)"
			if ! is_our_pid "$_pid" "$DAEMON_BIN"; then
				# pid 文件丢失/过期时全表扫描确认真死了再拉起
				_pid="$(find_daemon)"
			fi
			if [ -z "$_pid" ]; then
				_alive_streak=0
				if [ "$_dead_wait" -gt 0 ]; then
					_dead_wait=$((_dead_wait - _chunk))
					continue
				fi
				_dead_fails=$((_dead_fails + 1))
				log_msg "守护未运行，自动拉起（第 ${_dead_fails} 次）"
				# 拉起限时 25 秒：service 卡住（锁/扫描）不能让看护
				# 永久陪卡、日志截断与后续拉起全停。timeout 杀的是
				# service shell，已 nohup 拉起的守护不受影响。
				if command -v timeout >/dev/null 2>&1; then
					APPOPT_KEEPER_PID="$_self_pid" APPOPT_RELAUNCH=1 timeout -k 2 25 sh "${MODDIR}/service.sh" >> "$LOG_FILE" 2>&1 &
				else
					APPOPT_KEEPER_PID="$_self_pid" APPOPT_RELAUNCH=1 sh "${MODDIR}/service.sh" >> "$LOG_FILE" 2>&1 &
				fi
				_child=$!
				wait "$_child" 2>/dev/null
				_child=""
				_pid="$(cat "$PID_FILE" 2>/dev/null)"
				if is_our_pid "$_pid" "$DAEMON_BIN"; then
					log_msg "守护已自动拉起 pid=${_pid}"
					_dead_wait=0
				else
					case "$_dead_fails" in
						1) _dead_wait=10 ;;
						2) _dead_wait=30 ;;
						3) _dead_wait=60 ;;
						*) _dead_wait=120 ;;
					esac
					log_msg "守护自动拉起失败，${_dead_wait} 秒后重试"
				fi
				continue
			fi
			_alive_streak=$((_alive_streak + _chunk))
			[ "$_alive_streak" -ge 300 ] && _dead_fails=0
			# 8889 归属：守护活着但无人监听（Web 线程死/绑不上）
			# 连续 3 轮重启守护自愈（10 分钟冷却防循环）；
			# 他人占用只记日志，守护绑定重试线程会在端口空出后自愈
			[ "$_web_cooldown" -gt 0 ] && _web_cooldown=$((_web_cooldown - _chunk))
			_web_state="$(web_listen_state "$_pid")"
			case "$_web_state" in
				ours)
					_web_bad=0
					;;
				other:*)
					[ "$_web_bad" = "0" ] && log_msg "Web 端口 8889 被其它进程占用（${_web_state}），守护将自动重试绑定"
					_web_bad=1
					;;
				none)
					_web_bad=$((_web_bad + 1))
					if [ "$_web_bad" -ge 3 ] && [ "$_web_cooldown" -le 0 ]; then
						log_msg "守护运行中但 Web 端口 8889 无人监听，重启守护自愈"
						if is_our_pid "$_pid" "$DAEMON_BIN"; then
							kill "$_pid" 2>/dev/null
							_wi=0
							while [ "$_wi" -lt 10 ] && ! pid_gone "$_pid"; do sleep 0.2; _wi=$((_wi + 1)); done
							# TERM 无效的挂死守护必须 KILL，否则冷却 600 秒
							# 内无人再处理，Web 假死一直挂着
							if ! pid_gone "$_pid" && is_our_pid "$_pid" "$DAEMON_BIN"; then
								kill -9 "$_pid" 2>/dev/null
							fi
						fi
						_web_bad=0
						_web_cooldown=600
						continue
					fi
					;;
			esac
			_elapsed=$((_elapsed + _chunk))
			_clear_elapsed=$((_clear_elapsed + _chunk))
			if [ "$_clear_elapsed" -ge "$LOG_CLEAR_INTERVAL" ]; then
				_clear_elapsed=0
				_elapsed=0
				# 原地截断不换 inode，守护追加写不会出空洞
				[ -f "$LOG_FILE" ] && : > "$LOG_FILE" 2>/dev/null
				[ -f "${LOG_FILE}.1" ] && : > "${LOG_FILE}.1" 2>/dev/null
				# 清理后写标记行：守护平时无周期日志，空文件易误判停写；
				# 标记同时验证追加写仍正常
				echo "[$(date '+%Y-%m-%d %H:%M:%S' 2>/dev/null)] service: 日志已定期清理，后续日志继续写入" >> "$LOG_FILE" 2>/dev/null
				continue
			fi
			[ "$_elapsed" -lt "$LOG_INTERVAL" ] && continue
			_elapsed=0
			[ -f "$LOG_FILE" ] || continue
			_size="$(wc -c < "$LOG_FILE" 2>/dev/null | tr -d " ")"
			case "$_size" in ''|*[!0-9]*) continue ;; esac
			if [ "$_size" -gt "$LOG_MAX" ]; then
				_keep=$((LOG_MAX / 4))
				[ "$_keep" -gt 262144 ] && _keep=262144
				[ "$_keep" -lt 1024 ] && _keep=1024
				_tmp="${LOG_FILE}.tmp.$$"
				if tail -c "$_keep" "$LOG_FILE" > "$_tmp" 2>/dev/null; then
					cat "$_tmp" > "$LOG_FILE" 2>/dev/null
				fi
				rm -f "$_tmp"
			fi
		done
		case "$(cat "$TRIM_PID_FILE" 2>/dev/null)" in
			"${_self_pid}-"*) rm -f "$TRIM_PID_FILE" ;;
		esac
	) >/dev/null 2>&1 &
	_trim_pid="$!"
	# 子看护可能已立即退出（禁用）：父进程再写 pid 文件会把已死/
	# 已复用的 pid 写成看护身份，后续停看护可能误杀无关进程
	pid_gone "$_trim_pid" || echo "${_trim_pid}-$(proc_starttime_of "$_trim_pid")" > "$TRIM_PID_FILE" 2>/dev/null
}

wait_sys_boot_completed() {
	# 2 秒一查、最多约 120 秒：开机未完成就绑桌面/系统界面线程
	# 会卡桌面/解锁延迟（小米真机），等 boot_completed 再启动；
	# 超时仍启动（防 prop 异常守护永不起来）并记日志
	_i=60
	until [ "$(getprop_bounded sys.boot_completed)" = "1" ] || [ "$_i" -le 0 ]; do
		_i=$((_i - 1))
		sleep 2
	done
}

cd "$MODDIR" 2>/dev/null || exit 1

# 禁用判定：disable/remove 时不启动，并停掉已运行的守护。
# 停守护也要持单实例锁：无锁停会与并发启动者竞态（刚拉起的
# 新守护被停、或停完又被对方拉回）。锁拿不到也照停（禁用优先），
# 但停不掉如实退出非零，不假报已停。
if [ -e "${MODDIR}/disable" ] || [ -e "${MODDIR}/remove" ]; then
	acquire_lock
	if stop_daemon; then
		log_msg "模块已禁用/待卸载，不启动守护"
		exit 0
	fi
	log_msg "模块已禁用/待卸载，但守护/看护未能完全退出"
	exit 1
fi

# APPOPT_RELAUNCH=1 为看护/WebUI 自动拉起：系统早已开机完成，
# 不等开机、不清日志（保留守护死亡原因供排查）
if [ "${APPOPT_RELAUNCH:-}" != "1" ]; then
	wait_sys_boot_completed
	[ "$(getprop_bounded sys.boot_completed)" = "1" ] || log_msg "开机未完成已超时，仍启动守护"
fi

acquire_lock || exit 1

# 锁内复查禁用（等待开机期间可能被禁用）
if [ -e "${MODDIR}/disable" ] || [ -e "${MODDIR}/remove" ]; then
	if stop_daemon; then
		log_msg "模块已禁用/待卸载，不启动守护"
		exit 0
	fi
	log_msg "模块已禁用/待卸载，但守护/看护未能完全退出"
	exit 1
fi

# 已有自家守护在跑：认领 pid 文件，不重复启动
_existing="$(find_daemon)"
if [ -n "$_existing" ]; then
	# 双守护残留时只认领一个、另一个继续抢绑核/8889：停掉多余的
	# 自家守护与 eBPF（身份校验），只留认领的那个
	for _d in /proc/[0-9]*; do
		[ -d "$_d" ] || continue
		_comm="$(cat "${_d}/comm" 2>/dev/null)"
		case "$_comm" in
			AppOpt) _bin="$DAEMON_BIN" ;;
			AppOpt-ebpf) continue ;;
			*) continue ;;
		esac
		_dup="${_d#/proc/}"
		[ "$_dup" = "$_existing" ] && continue
		if is_our_pid "$_dup" "$_bin"; then
			log_msg "发现多余守护 pid=${_dup}，停掉只留 pid=${_existing}"
			kill "$_dup" 2>/dev/null
		fi
	done
	echo "$_existing" > "$PID_FILE" 2>/dev/null
	ensure_trimmer
	log_msg "守护已在运行 pid=${_existing}，跳过重复启动"
	exit 0
fi
rm -f "$PID_FILE"

# 旧日志迁移：runtime/AppOpt.log(.1) 并入模块根目录 AppOpt.log(.1)
for _old_log in "${MODDIR}/runtime/AppOpt.log" "${MODDIR}/runtime/AppOpt.log.1"; do
	[ -f "$_old_log" ] || continue
	_new_log="${MODDIR}/${_old_log##*/}"
	tail -c 262144 "$_old_log" >> "$_new_log" 2>/dev/null && rm -f "$_old_log"
done

# 重启后日志自动清理一遍：启动守护前清空旧日志与轮转日志，
# 本次开机日志从标记行重新记，不带上次残留。
# 自动拉起（APPOPT_RELAUNCH=1）不清，死亡原因日志留着排查
if [ "${APPOPT_RELAUNCH:-}" != "1" ]; then
	[ -f "$LOG_FILE" ] && : > "$LOG_FILE" 2>/dev/null
	[ -f "${LOG_FILE}.1" ] && : > "${LOG_FILE}.1" 2>/dev/null
	echo "[$(date '+%Y-%m-%d %H:%M:%S' 2>/dev/null)] service: 重启后日志已自动清理" >> "$LOG_FILE" 2>/dev/null
fi

if [ ! -x "$DAEMON_BIN" ]; then
	log_msg "守护二进制不存在或不可执行: ${DAEMON_BIN}"
	exit 1
fi

touch "$LOG_FILE" 2>/dev/null; chmod 600 "$LOG_FILE" 2>/dev/null
nohup "$DAEMON_BIN" -w >> "$LOG_FILE" 2>&1 &
_daemon_pid="$!"
echo "$_daemon_pid" > "$PID_FILE" 2>/dev/null
[ "$(cat "$PID_FILE" 2>/dev/null)" = "$_daemon_pid" ] || log_msg "pid 文件写入失败，看护将靠全表扫描认领守护"

# 启动即退检测：0.2 秒一查、最多约 1 秒，活着就立刻返回不干等
_i=0
while [ "$_i" -lt 5 ]; do
	if pid_gone "$_daemon_pid"; then
		log_msg "守护启动后立即退出 pid=${_daemon_pid}，详见上方日志"
		rm -f "$PID_FILE"
		exit 1
	fi
	sleep 0.2; _i=$((_i + 1))
done
if ! is_our_pid "$_daemon_pid" "$DAEMON_BIN"; then
	log_msg "守护启动后立即退出 pid=${_daemon_pid}，详见上方日志"
	rm -f "$PID_FILE"
	exit 1
fi

# Web 端口真监听校验（8889=0x22B9，状态 0A=LISTEN）：0.2 秒一查
# 最多约 1.6 秒，监听即走不拖安装；没监听只记日志不杀守护，
# 守护侧绑定重试线程会自愈（旧守护占端口时等其退出后自动绑上）
_i=0
_web_state="none"
while [ "$_i" -lt 8 ]; do
	_web_state="$(web_listen_state "$_daemon_pid")"
	[ "$_web_state" = "ours" ] && break
	sleep 0.2; _i=$((_i + 1))
done
case "$_web_state" in
	ours) ;;
	other:*) log_msg "守护已启动但 Web 端口 8889 被其它进程占用（${_web_state}），守护将自动重试绑定" ;;
	*) log_msg "守护已启动但 Web 端口 8889 暂未监听，守护将自动重试绑定" ;;
esac

ensure_trimmer
log_msg "守护已启动 pid=${_daemon_pid}"

# 如需暂停绿厂oiface请将下面一行的#号注释删掉，恢复则将0改成1
# [ -n "$(getprop persist.sys.oiface.enable)" ] && setprop persist.sys.oiface.enable 0

# 如需禁用米系机型joyose请将下面pm命令前的#号删掉
# pm disable-user com.xiaomi.joyose; pm clear com.xiaomi.joyose

exit 0
