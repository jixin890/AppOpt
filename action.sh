#!/system/bin/sh
# ============================================================
# action.sh - Magisk 操作按钮脚本：模式查看与切换 + 每日问候
# 在管理器中点击本模块的“执行”按钮时运行
# 音量+（上）= 默认模式，音量-（下）= asoul 模式；
# 60 秒无操作保持当前模式不变。
#
# 约定（与 customize.sh 同一套读写逻辑，两处改动须同步）：
# 选择存模块目录 AppOpt.json 的字符串字段
# "run_mode": "default"（默认模式，全部线程）| "asoul"（asoul 模式，
# 只保留日常线程，游戏线程不加载、不干预，日常线程原绑定不变）。
# json 不存在/为空/无 { 时创建最小 json；已有 json 只改 run_mode
# 字段、其余设置原样保留。旧值 "daily" 与旧版 webui_settings.prop
# 的 dailymode=on 读时迁移为 asoul。
#
# 生效方式（与守护现有机制对齐，不新编字段）：守护只在启动时读
# AppOpt.json，运行中改文件不会自动生效；运行中切换走守护 Web API
# POST http://127.0.0.1:8889/api/config {"run_mode": ...}
# （token 读 runtime/.web_token 作 X-AppOpt-Token 头，守护收到后
# 即时切换、触发重扫并自行落盘）。API 不通时回退重启守护：身份
# 校验后停掉守护，再跑 service.sh 按其启停方式拉起，启动时重读
# AppOpt.json。守护未运行时只保存，下次启动/重启后生效。
# ============================================================
export PATH="${PATH}:/data/adb/magisk:/data/adb/ksu/bin:/data/adb/ap/bin"
case "$0" in */*) MODDIR="${0%/*}" ;; *) MODDIR="$(pwd 2>/dev/null)" ;; esac
case "$MODDIR" in /*) ;; *) MODDIR="$(cd "$MODDIR" 2>/dev/null && pwd)" ;; esac
if ! grep -q '^id=AppOpt_Jixin[[:space:]]*$' "${MODDIR}/module.prop" 2>/dev/null; then
	MODDIR="/data/adb/modules/AppOpt_Jixin"
fi

# 有界读取 cmdline：目标进程退出竞态可能让读取卡死，timeout 管辖
# 打开+读取（路径作参数传内层 sh）；无 timeout 时回退原读法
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
PROC_START=""
proc_starttime() {
	PROC_START=""
	_st=""; IFS= read -r _st < "/proc/$1/stat" 2>/dev/null || return 1
	_rest="${_st##*) }"; _n=0
	for _f in $_rest; do _n=$((_n+1)); [ "$_n" = "20" ] && { PROC_START="$_f"; break; }; done
	case "$PROC_START" in ''|*[!0-9]*) PROC_START=""; return 1 ;; esac
}
pid_alive() { [ -n "$1" ] && [ -d "/proc/$1" ]; }
# 僵尸进程 /proc 仍在但已死，判死/找守护时都不能算活着
proc_is_zombie() {
	_st=""; IFS= read -r _st < "/proc/$1/stat" 2>/dev/null || return 1
	_rest="${_st##*) }"
	[ "${_rest%% *}" = "Z" ]
}
pid_gone() { ! pid_alive "$1" || proc_is_zombie "$1"; }

# 读 json 的 run_mode 字符串：输出 default|asoul，无/非法输出空
read_run_mode_json() {
	[ -f "$1" ] || { echo ""; return; }
	_v="$(sed -n 's/.*"run_mode"[[:space:]]*:[[:space:]]*"\([A-Za-z][A-Za-z]*\)".*/\1/p' "$1" 2>/dev/null | head -n 1)"
	[ -z "$_v" ] && _v="$(sed -n 's/.*"mode"[[:space:]]*:[[:space:]]*"\(default\|asoul\|daily\)".*/\1/p' "$1" 2>/dev/null | head -n 1)"
	case "$_v" in
		asoul|daily) echo "asoul" ;;
		default) echo "default" ;;
		*) echo "" ;;
	esac
}
# json 里 run_mode 的原始值（未归一，用于判断旧值是否需迁移落盘）
read_run_mode_raw() {
	[ -f "$1" ] || { echo ""; return; }
	sed -n 's/.*"run_mode"[[:space:]]*:[[:space:]]*"\([A-Za-z][A-Za-z]*\)".*/\1/p' "$1" 2>/dev/null | head -n 1
}
# 写 json 的 run_mode 字段（原子替换，失败返回非零不假报成功）
write_run_mode_json() {
	_file="$1"; _val="$2"
	case "$_val" in default|asoul) ;; *) return 1 ;; esac
	_tmp="${_file}.tmp.$$"
	rm -f "$_tmp" 2>/dev/null
	if [ ! -s "$_file" ] || ! grep -q '{' "$_file" 2>/dev/null; then
		printf '{\n  "run_mode": "%s"\n}\n' "$_val" > "$_tmp" 2>/dev/null || { rm -f "$_tmp"; return 1; }
	elif grep -q '"run_mode"[[:space:]]*:' "$_file" 2>/dev/null; then
		sed -e 's/"run_mode"[[:space:]]*:[[:space:]]*"[A-Za-z]*"/"run_mode": "'"$_val"'"/' \
		    -e 's/"run_mode"[[:space:]]*:[[:space:]]*[0-9][0-9]*/"run_mode": "'"$_val"'"/' \
		    -e 's/"run_mode"[[:space:]]*:[[:space:]]*[A-Za-z][A-Za-z]*/"run_mode": "'"$_val"'"/' \
		    "$_file" > "$_tmp" 2>/dev/null || { rm -f "$_tmp"; return 1; }
	elif [ "$(tr -d ' \t\r\n' < "$_file" 2>/dev/null)" = "{}" ]; then
		printf '{\n  "run_mode": "%s"\n}\n' "$_val" > "$_tmp" 2>/dev/null || { rm -f "$_tmp"; return 1; }
	else
		awk -v V="$_val" 'BEGIN{done=0}
			!done && /\{/ { i=index($0,"{"); print substr($0,1,i);
				print "  \"run_mode\": \"" V "\",";
				rest=substr($0,i+1); if (rest ~ /[^[:space:]]/) print rest;
				done=1; next }
			{print} END{exit !done}' "$_file" > "$_tmp" 2>/dev/null \
			|| { rm -f "$_tmp"; return 1; }
	fi
	# 回读校验写对了才替换原文件
	[ "$(read_run_mode_json "$_tmp")" = "$_val" ] || { rm -f "$_tmp"; return 1; }
	chmod 600 "$_tmp" 2>/dev/null
	mv -f "$_tmp" "$_file" 2>/dev/null || { rm -f "$_tmp"; return 1; }
}
run_mode_name() { [ "$1" = "asoul" ] && echo "asoul" || echo "默认"; }
run_mode_desc() {
	if [ "$1" = "asoul" ]; then
		echo "只保留日常线程，游戏线程不加载、不干预，日常线程原绑定不变"
	else
		echo "全部线程"
	fi
}
# 当前模式：json → 旧版 dailymode 开关 → 默认
read_current_mode() {
	_cur="$(read_run_mode_json "${MODDIR}/AppOpt.json")"
	if [ -z "$_cur" ] && [ -f "${MODDIR}/webui_settings.prop" ]; then
		_dm="$(sed -n 's/^dailymode=//p' "${MODDIR}/webui_settings.prop" 2>/dev/null | tail -n 1 | tr -d ' \r')"
		case "$_dm" in
			on) _cur="asoul" ;;
			off) _cur="default" ;;
		esac
	fi
	[ -n "$_cur" ] || _cur="default"
	echo "$_cur"
}

# 找自家守护 pid：只认 pid 文件 + exe/cmdline 身份校验，
# 他人同名进程不冒充本模块运行中（与 service.sh 同口径）。
# 找到输出 pid，未找到输出空。
find_daemon_pid() {
	_pf=""; [ -f "${MODDIR}/runtime/AppOpt.pid" ] && IFS= read -r _pf < "${MODDIR}/runtime/AppOpt.pid" 2>/dev/null
	case "$_pf" in ''|*[!0-9]*) _pf="" ;; esac
	_scan=""
	for _d in /proc/[0-9]*; do
		[ -d "$_d" ] || continue
		[ "$(cat "${_d}/comm" 2>/dev/null)" = "AppOpt" ] && _scan="${_scan} ${_d#/proc/}"
	done
	for _cand in $_pf $(command -v timeout >/dev/null 2>&1 && timeout -k 1 2 pidof AppOpt 2>/dev/null || pidof AppOpt 2>/dev/null) $_scan; do
		if is_our_daemon_pid "$_cand"; then echo "$_cand"; return 0; fi
	done
	echo ""
}
# 单 pid 身份校验（exe/cmdline 首参/解释器第二参，他人同名不认）
is_our_daemon_pid() {
	_cand="$1"
	case "$_cand" in ''|*[!0-9]*) return 1 ;; esac
	[ -d "/proc/$_cand" ] || return 1
	proc_is_zombie "$_cand" && return 1
	_exe="$(readlink "/proc/$_cand/exe" 2>/dev/null)"
	_exe="${_exe% (deleted)}"
	[ "$_exe" = "${MODDIR}/AppOpt" ] && return 0
	cmdline_of "/proc/$_cand/cmdline"; _cmd="$CMD_LINE"
	_arg0="${_cmd%% *}"
	case "$_arg0" in
		"${MODDIR}/AppOpt"|*/AppOpt_Jixin/AppOpt) return 0 ;;
	esac
	case "${_arg0##*/}" in
		sh|bash|mksh|ash)
			_rest="${_cmd#* }"
			case "${_rest%% *}" in "${MODDIR}/AppOpt"|*/AppOpt_Jixin/AppOpt) return 0 ;; esac
			;;
	esac
	return 1
}
# 全部自家守护 pid（双守护时重启须全停，只停一个另一个还占
# 8889/旧模式，service.sh 见已有守护也不会拉新守护）
find_all_daemon_pids() {
	_out=""
	for _d in /proc/[0-9]*; do
		[ -d "$_d" ] || continue
		[ "$(cat "${_d}/comm" 2>/dev/null)" = "AppOpt" ] || continue
		_cand="${_d#/proc/}"
		is_our_daemon_pid "$_cand" && _out="${_out} ${_cand}"
	done
	_pf=""; [ -f "${MODDIR}/runtime/AppOpt.pid" ] && IFS= read -r _pf < "${MODDIR}/runtime/AppOpt.pid" 2>/dev/null
	case " ${_out} " in
		*" ${_pf} "*) ;;
		*) is_our_daemon_pid "$_pf" && _out="${_out} ${_pf}" ;;
	esac
	echo "$_out"
}
show_daemon_status() {
	_pid="$(find_daemon_pid)"
	if [ -n "$_pid" ]; then
		echo "- 守护状态：运行中 [PID: ${_pid}]"
	else
		echo "- 守护状态：未运行（重启后自动启动）"
	fi
}

# 经守护 Web API 即时切换模式（守护触发重扫并自行落盘）。
# token 只读不打印；无 token/客户端不可用/响应非 ok 返回非零，
# 由调用方回退重启守护。客户端依次试 curl、wget、nc，均限时。
api_set_run_mode() {
	_val="$1"
	case "$_val" in default|asoul) ;; *) return 1 ;; esac
	_token=""
	[ -f "${MODDIR}/runtime/.web_token" ] && IFS= read -r _token < "${MODDIR}/runtime/.web_token" 2>/dev/null
	_token="$(printf '%s' "$_token" | tr -d ' \t\r\n')"
	case "$_token" in ''|*[!A-Za-z0-9_-]*) return 1 ;; esac
	[ "${#_token}" -ge 32 ] && [ "${#_token}" -le 128 ] || return 1
	_body="{\"run_mode\":\"${_val}\"}"
	_url="http://127.0.0.1:8889/api/config"
	_resp=""
	if command -v curl >/dev/null 2>&1; then
		_resp="$(curl -s -m 3 -X POST -H 'Content-Type: application/json' \
			-H "X-AppOpt-Token: ${_token}" --data "$_body" "$_url" 2>/dev/null)"
	fi
	case "$_resp" in *'"ok":true'*|*'"ok": true'*) return 0 ;; esac
	if command -v wget >/dev/null 2>&1; then
		_resp="$(wget -q -T 3 -O - --header='Content-Type: application/json' \
			--header="X-AppOpt-Token: ${_token}" --post-data="$_body" "$_url" 2>/dev/null)"
	fi
	case "$_resp" in *'"ok":true'*|*'"ok": true'*) return 0 ;; esac
	if command -v nc >/dev/null 2>&1; then
		_req="POST /api/config HTTP/1.1\r\nHost: 127.0.0.1:8889\r\nContent-Type: application/json\r\nX-AppOpt-Token: ${_token}\r\nContent-Length: ${#_body}\r\nConnection: close\r\n\r\n${_body}"
		if command -v timeout >/dev/null 2>&1; then
			_resp="$(printf '%b' "$_req" | timeout -k 1 4 nc -w 3 127.0.0.1 8889 2>/dev/null)"
		else
			_resp="$(printf '%b' "$_req" | nc -w 3 127.0.0.1 8889 2>/dev/null)"
		fi
	fi
	case "$_resp" in *'"ok":true'*|*'"ok": true'*) return 0 ;; esac
	return 1
}

# 回退生效：停守护后跑 service.sh 拉起（启动时重读 AppOpt.json）。
# 停前重新身份校验防 pid 复用误杀；模块已禁用时不重启。
restart_daemon() {
	{ [ -e "${MODDIR}/disable" ] || [ -e "${MODDIR}/remove" ]; } && return 1
	[ -f "${MODDIR}/service.sh" ] || return 1
	# 全量停：全部自家守护 + eBPF 辅助，逐个记 starttime，
	# KILL 前复验身份+starttime 防 pid 复用误杀
	_targets=""
	for _pid in $(find_all_daemon_pids); do
		proc_starttime "$_pid"
		_targets="${_targets} ${_pid}:${PROC_START}"
	done
	for _d in /proc/[0-9]*; do
		[ -d "$_d" ] || continue
		[ "$(cat "${_d}/comm" 2>/dev/null)" = "AppOpt-ebpf" ] || continue
		_ep="${_d#/proc/}"
		_exe="$(readlink "/proc/$_ep/exe" 2>/dev/null)"; _exe="${_exe% (deleted)}"
		case "$_exe" in
			"${MODDIR}/AppOpt-ebpf"|*/AppOpt_Jixin/AppOpt-ebpf)
				proc_starttime "$_ep"
				_targets="${_targets} ${_ep}:${PROC_START}"
				;;
		esac
	done
	for _m in $_targets; do
		kill "${_m%%:*}" 2>/dev/null
	done
	_i=0
	while [ "$_i" -lt 5 ]; do
		_alive=""
		for _m in $_targets; do
			pid_gone "${_m%%:*}" || _alive="${_alive} ${_m}"
		done
		[ -z "$_alive" ] && break
		sleep 1; _i=$((_i+1))
	done
	for _m in $_alive; do
		_pid="${_m%%:*}"; _start="${_m#*:}"
		if { [ -z "$_start" ] || { proc_starttime "$_pid" && [ "$PROC_START" = "$_start" ]; }; } \
			&& { is_our_daemon_pid "$_pid" || [ "$(cat "/proc/$_pid/comm" 2>/dev/null)" = "AppOpt-ebpf" ]; }; then
			kill -9 "$_pid" 2>/dev/null
		fi
	done
	_i=0
	while [ "$_i" -lt 3 ]; do
		_still=""
		for _m in $_targets; do
			pid_gone "${_m%%:*}" || _still="${_still} ${_m}"
		done
		[ -z "$_still" ] && break
		sleep 1; _i=$((_i+1))
	done
	[ -z "$_still" ] || return 1
	# 看护可能已抢先把守护拉回来（新进程读的是新 AppOpt.json，
	# 即新模式）：pid 不在旧目标集里即已生效，不能误报失败。
	# 残留的若是旧目标 pid 才算没停干净。
	_now="$(find_daemon_pid)"
	if [ -n "$_now" ]; then
		case " $_targets " in
			*" ${_now}:"*) return 1 ;;
			*) return 0 ;;
		esac
	fi
	# APPOPT_RELAUNCH=1：系统运行中重启不等 boot_completed
	# （旧版 prop 异常时 service 会等满 120 秒，action 陪卡），
	# 也不清日志。service 限时 25 秒，超时杀 shell 不杀已拉起守护。
	if command -v timeout >/dev/null 2>&1; then
		APPOPT_RELAUNCH=1 timeout -k 2 25 sh "${MODDIR}/service.sh" >/dev/null 2>&1
	else
		APPOPT_RELAUNCH=1 sh "${MODDIR}/service.sh" >/dev/null 2>&1
	fi
	[ -n "$(find_daemon_pid)" ]
}

# 保存并生效目标模式；成功/部分成功都明确说明，不假报。
# 返回 0=已保存（生效情况看输出），1=保存失败保持原模式。
apply_run_mode() {
	if [ -e "${MODDIR}/disable" ] || [ -e "${MODDIR}/remove" ]; then
		echo "- ⚠ 模块已禁用/待卸载，不切换模式"
		return 1
	fi
	_target="$1"
	_tname="$(run_mode_name "$_target")"
	if ! write_run_mode_json "${MODDIR}/AppOpt.json" "$_target"; then
		echo "- ⚠ 切换失败（AppOpt.json 写入失败），保持当前模式：$(run_mode_name "$(read_current_mode)")模式"
		return 1
	fi
	# 回读确认落盘的是新模式
	if [ "$(read_run_mode_json "${MODDIR}/AppOpt.json")" != "$_target" ]; then
		echo "- ⚠ 切换失败（AppOpt.json 回读不一致），保持当前模式：$(run_mode_name "$(read_current_mode)")模式"
		return 1
	fi
	echo "- 已切换为：${_tname}模式（$(run_mode_desc "$_target")）"
	_pid="$(find_daemon_pid)"
	if [ -z "$_pid" ]; then
		echo "- 守护未运行，模式已保存，下次启动/重启后生效"
	elif api_set_run_mode "$_target"; then
		echo "- 守护已即时生效（已触发重扫）"
	elif restart_daemon; then
		echo "- 守护已重启，新模式已生效 [PID: $(find_daemon_pid)]"
	else
		echo "- ⚠ 守护未能即时生效，模式已保存，下次启动/重启后生效"
	fi
	return 0
}

# 音量键选择：返回 0=音量+，1=音量-，2=超时/无按键
# 30 轮 x 2 秒 = 60 秒；VOLKEY_TRIES/VOLKEY_WAIT 仅供测试注入
mode_choose_volkey() {
	_tries=0
	_tries_max=${VOLKEY_TRIES:-30}
	case "$_tries_max" in ''|*[!0-9]*|0) _tries_max=30 ;; esac
	_wait=${VOLKEY_WAIT:-2}
	case "$_wait" in ''|*[!0-9]*) _wait=2 ;; esac
	while [ "$_tries" -lt "$_tries_max" ]; do
		_tries=$((_tries+1))
		_evf="${MODDIR}/.volkey.tmp.$$"
		getevent -c 1 > "$_evf" 2>/dev/null &
		_gpid=$!
		proc_starttime "$_gpid"; _gstart="$PROC_START"
		# 细粒度等待：按键一到 getevent 即退出，不睡满整轮才判定
		_slices=$((_wait * 5)); _si=0
		while [ "$_si" -lt "$_slices" ]; do
			pid_gone "$_gpid" && break
			sleep 0.2; _si=$((_si + 1))
		done
		if ! pid_gone "$_gpid" && { [ -z "$_gstart" ] || { proc_starttime "$_gpid" && [ "$PROC_START" = "$_gstart" ]; }; }; then
			cmdline_of "/proc/$_gpid/cmdline"; case "$CMD_LINE" in *getevent*) kill "$_gpid" 2>/dev/null ;; esac
		fi
		# 有界等待：getevent 不响应 TERM 时旧版 wait 无限卡 action
		_wi=0
		while [ "$_wi" -lt 10 ] && ! pid_gone "$_gpid"; do sleep 0.1; _wi=$((_wi + 1)); done
		if ! pid_gone "$_gpid" && { [ -z "$_gstart" ] || { proc_starttime "$_gpid" && [ "$PROC_START" = "$_gstart" ]; }; }; then
			cmdline_of "/proc/$_gpid/cmdline"; case "$CMD_LINE" in *getevent*) kill -9 "$_gpid" 2>/dev/null ;; esac
			_wi=0
			while [ "$_wi" -lt 10 ] && ! pid_gone "$_gpid"; do sleep 0.1; _wi=$((_wi + 1)); done
		fi
		pid_gone "$_gpid" && wait "$_gpid" 2>/dev/null
		_ev=""
		if [ -f "$_evf" ]; then
			while IFS= read -r _el || [ -n "$_el" ]; do
				case "$_el" in *" 0073 00000001"*|*" 0072 00000001"*) _ev="$_el"; break ;; esac
			done < "$_evf" 2>/dev/null
		fi
		rm -f "$_evf"
		case "$_ev" in
			*" 0073 "*) return 0 ;;
			*" 0072 "*) return 1 ;;
		esac
		# 轮间不睡，避免盲区漏按键
	done
	return 2
}

# ---------- 每日一句话（按一年中的第几天轮换） ----------
daily_sentence() {
	_doy="${1:-$(date +%j 2>/dev/null)}"
	while :; do case "$_doy" in 0?*) _doy="${_doy#0}" ;; *) break ;; esac; done
	[ -z "$_doy" ] && _doy=1
	_d=$((_doy % 14))
	case "$_d" in
		0) echo "新的一天，手机稳稳的，你也是。" ;;
		1) echo "把今天过成值得记录的一天。" ;;
		2) echo "慢一点也没关系，方向对了就行。" ;;
		3) echo "好好吃饭，好好睡觉，手机交给模块管。" ;;
		4) echo "今天的阳光和电量，都值得珍惜。" ;;
		5) echo "生活不止有工作，还有刚好的风。" ;;
		6) echo "把复杂留给昨天，今天只管轻装上阵。" ;;
		7) echo "愿你每一次点亮屏幕，都有好消息。" ;;
		8) echo "省电是本事，流畅也是，asoul 模式都给你了。" ;;
		9) echo "别让手机发烫，也别让日子发烫。" ;;
		10) echo "一杯热水，一格电量，刚刚好。" ;;
		11) echo "今天也要对自己好一点。" ;;
		12) echo "风大就添衣，电量低就开 asoul 模式。" ;;
		*) echo "平凡的一天，也值得认真对待。" ;;
	esac
}

# ---------- 时段问候 ----------
time_greeting() {
	_h="${1:-$(date +%H 2>/dev/null)}"
	while :; do case "$_h" in 0?*) _h="${_h#0}" ;; *) break ;; esac; done
	[ -z "$_h" ] && _h=0
	if [ "$_h" -ge 5 ] && [ "$_h" -lt 12 ]; then
		_greet="早上好"
	elif [ "$_h" -ge 12 ] && [ "$_h" -lt 14 ]; then
		_greet="中午好"
	elif [ "$_h" -ge 14 ] && [ "$_h" -lt 18 ]; then
		_greet="下午好"
	else
		_greet="晚上好"
	fi
	if [ "$_h" -ge 5 ] && [ "$_h" -lt 10 ]; then
		_meal="早饭吃了吗？"
	elif [ "$_h" -ge 11 ] && [ "$_h" -lt 14 ]; then
		_meal="午饭吃了吗？"
	elif [ "$_h" -ge 17 ] && [ "$_h" -lt 21 ]; then
		_meal="晚饭吃了吗？"
	else
		_meal="记得按时吃饭，别饿着。"
	fi
	echo "${_greet}！${_meal}"
}

echo "**************************************************"
echo " 线程优化 模式切换"
echo "**************************************************"
cur="$(read_current_mode)"
cur_name="$(run_mode_name "$cur")"
echo "- 当前模式：${cur_name}模式（$(run_mode_desc "$cur")）"
show_daemon_status
echo ""
echo " 请选择（音量键选择，60 秒内）："
echo "   音量+（上）: 默认模式（全部线程）"
echo "   音量-（下）: asoul 模式（只保留日常线程）"
echo "   超时不按  : 保持当前模式不变"
if command -v getevent >/dev/null 2>&1; then
	mode_choose_volkey
	_vk=$?
	case "$_vk" in
		0) _target="default" ;;
		1) _target="asoul" ;;
		*) _target="" ;;
	esac
	if [ -n "$_target" ]; then
		_tname="$(run_mode_name "$_target")"
		if [ "$cur" = "$_target" ] && [ "$(read_run_mode_raw "${MODDIR}/AppOpt.json")" = "$_target" ]; then
			echo "- 已经是${_tname}模式，无需切换"
		else
			# 含旧值迁移（daily/dailymode → asoul）也走保存+生效
			apply_run_mode "$_target"
		fi
	else
		# 超时保持也把旧 dailymode/daily 迁移落盘 json，显示与守护一致
		[ "$(read_run_mode_raw "${MODDIR}/AppOpt.json")" = "$cur" ] || \
			write_run_mode_json "${MODDIR}/AppOpt.json" "$cur" 2>/dev/null
		echo "- 未检测到按键，保持当前模式：${cur_name}模式"
	fi
else
	[ "$(read_run_mode_raw "${MODDIR}/AppOpt.json")" = "$cur" ] || \
		write_run_mode_json "${MODDIR}/AppOpt.json" "$cur" 2>/dev/null
	echo "- 未检测到按键工具，保持当前模式：${cur_name}模式"
fi

# 最终确认：回读落盘模式 + 守护状态，与上面选择结果对齐
_final="$(read_current_mode)"
echo "--------------------------------------------------"
echo "- 当前模式：$(run_mode_name "$_final")模式（$(run_mode_desc "$_final")）"
show_daemon_status
eff_cfg="${MODDIR}/applist.conf"
if [ -f "$eff_cfg" ]; then
	total=$(awk '{ sub(/\r$/, "") } /^[[:space:]]*#/ { next } /^[[:space:]]*$/ { next } /=/ { n++ } END { print n+0 }' "$eff_cfg" 2>/dev/null)
	echo "- 已加载规则：${total} 条"
fi
echo "--------------------------------------------------"
_now="$(date '+%j %H' 2>/dev/null)"
echo " 每日一句话：$(daily_sentence "${_now%% *}")"
echo " $(time_greeting "${_now##* }")"
echo "**************************************************"
