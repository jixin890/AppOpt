SKIPUNZIP=0
# ---------- 环境兼容（v252 搬入适配） ----------
# 管理器安装环境通常已提供 ui_print/grep_prop/abort/set_perm 与
# MODPATH；缺失时给等价兜底，避免某一管理器下安装脚本直接报错。
export PATH="${PATH}:/data/adb/magisk:/data/adb/ksu/bin:/data/adb/ap/bin"
export TZ="Asia/Shanghai"
[ -n "$MODPATH" ] || MODPATH="${0%/*}"
case "$MODPATH" in
	/*) ;;
	*) MODPATH="$(cd "$MODPATH" 2>/dev/null && pwd)" ;;
esac
[ -n "$MODPATH" ] || MODPATH="$(pwd 2>/dev/null)"
command -v ui_print >/dev/null 2>&1 || ui_print() { echo "$*"; }
command -v grep_prop >/dev/null 2>&1 || grep_prop() {
	sed -n "s/^$1=//p" "$2" 2>/dev/null | head -n 1
}
command -v abort >/dev/null 2>&1 || abort() { ui_print "$*"; exit 1; }
command -v set_perm >/dev/null 2>&1 || set_perm() {
	# set_perm <文件> <uid> <gid> <权限> [SELinux上下文]
	chmod "$4" "$1" 2>/dev/null
}
# 外部命令限时：守护 -v/getprop/pgrep 卡住不能让安装无限等
run_bounded() {
	_secs="$1"; shift
	if command -v timeout >/dev/null 2>&1; then timeout -k 2 "$_secs" "$@"; else "$@"; fi
}
command -v set_perm_recursive >/dev/null 2>&1 || set_perm_recursive() {
	# set_perm_recursive <目录> <uid> <gid> <目录权限> <文件权限>
	[ -d "$1" ] || return 0
	find "$1" -type d -exec chmod "$4" {} + 2>/dev/null
	find "$1" -type f -exec chmod "$5" {} + 2>/dev/null
}
check_magisk_version() {
	_prop="${TMPDIR}/module.prop"
	[ -f "$_prop" ] || _prop="${MODPATH}/module.prop"
	ui_print "********************************************"
	ui_print "  线程优化 安装中……"
	ui_print "********************************************"
	ui_print "- 模块版本: $(grep_prop version "$_prop") ($(grep_prop versionCode "$_prop"))"
	ui_print "- $(grep_prop description "$_prop")"
	case "$MAGISK_VER_CODE" in ''|*[!0-9]*) MAGISK_VER_CODE=0 ;; esac
	# 仅真 Magisk 环境查版本下限；KernelSU/APatch 不误报 Magisk 版本
	if [ -z "$APATCH_VER_CODE" ] && [ -z "$KSU_KERNEL_VER_CODE" ] \
		&& [ "$MAGISK_VER_CODE" -gt 0 ] && [ "$MAGISK_VER_CODE" -lt 20400 ]; then
		ui_print "********************************************"
		ui_print "! 请安装 Magisk v20.4+ (20400+)"
		abort    "********************************************"
	fi
}
check_required_files() {
	REQUIRED_FILE_LIST="/sys/devices/system/cpu/present /proc/loadavg"
	for REQUIRED_FILE in $REQUIRED_FILE_LIST; do
		if [ ! -e "$REQUIRED_FILE" ]; then
			ui_print "********************************************"
			ui_print "! $REQUIRED_FILE 文件不存在"
			ui_print "! 请联系模块作者"
			abort    "********************************************"
		fi
	done
}
extract_bin() {
	ui_print "********************************************"
	# 架构选择（v252 搬入适配 Rust 守护）：优先管理器给的 ARCH，
	# 缺失/未知时按 ro.product.cpu.abi 推导；不支持当场中止并说明。
	_abi_dir=""
	case "$ARCH" in
		arm64) _abi_dir="arm64-v8a" ;;
		x64) _abi_dir="x86_64" ;;
		*)
			_abi="$(getprop_safe ro.product.cpu.abi)"
			case "$_abi" in
				arm64-v8a) ARCH="arm64"; _abi_dir="arm64-v8a" ;;
				x86_64) ARCH="x64"; _abi_dir="x86_64" ;;
				*)
					ui_print "! 无法获取设备架构或不支持的架构: ARCH=${ARCH:-空} abi=${_abi:-空}"
					abort "********************************************"
					;;
			esac
			;;
	esac
	if [ ! -f "$MODPATH/bin/$_abi_dir/AppOpt" ]; then
		ui_print "! 模块包内缺少 $_abi_dir 守护进程，请检查模块zip文件是否损坏"
		abort "********************************************"
	fi
	# 原子替换：先 cp 到临时文件再 mv 改名。直接 cp 覆盖运行中
	# 旧守护的二进制会截断其 inode（ETXTBSY/旧进程映像损坏），
	# rename 换新 inode，旧进程不受影响、停旧后新守护用新文件
	if ! cp "$MODPATH/bin/$_abi_dir/AppOpt" "$MODPATH/.AppOpt.new" \
		|| ! chmod 755 "$MODPATH/.AppOpt.new" \
		|| ! mv -f "$MODPATH/.AppOpt.new" "$MODPATH/AppOpt"; then
		rm -f "$MODPATH/.AppOpt.new" 2>/dev/null
		ui_print "! 守护进程二进制复制失败, 安装中止"
		abort "********************************************"
	fi
	# AppOpt-ebpf 是 eBPF 对象（非可执行程序）；缺失时守护回退
	# /proc 轮询，只警告不中止。复制成功才删 bin/，失败可补救。
	if [ -f "$MODPATH/bin/$_abi_dir/AppOpt-ebpf" ]; then
		{ cp "$MODPATH/bin/$_abi_dir/AppOpt-ebpf" "$MODPATH/.AppOpt-ebpf.new" \
			&& mv -f "$MODPATH/.AppOpt-ebpf.new" "$MODPATH/AppOpt-ebpf"; } \
			|| { rm -f "$MODPATH/.AppOpt-ebpf.new" 2>/dev/null; ui_print "! AppOpt-ebpf 复制失败, eBPF 不可用将回退 /proc 轮询"; }
	else
		ui_print "! 未找到 AppOpt-ebpf, eBPF 不可用将回退 /proc 轮询"
	fi
	if ! chmod 755 "$MODPATH/AppOpt"; then
		ui_print "! 守护进程二进制 chmod 失败, 安装中止"
		abort "********************************************"
	fi
	[ -f "$MODPATH/AppOpt-ebpf" ] && chmod 755 "$MODPATH/AppOpt-ebpf" 2>/dev/null
	if [ ! -f "$MODPATH/AppOpt" ] || [ ! -x "$MODPATH/AppOpt" ]; then
		ui_print "! 守护进程二进制不存在或不可执行, 安装中止"
		abort "********************************************"
	fi
	rm -rf "$MODPATH/bin"
	ui_print "- 架构: $ARCH ($_abi_dir) ✓"
	# 守护自检（v252 搬入）：系统运行中安装立即验证能执行，
	# 跑不起来当场提示而非装完才发现不生效；recovery 环境
	# 二进制可能暂时跑不起来，不自检不误中止。失败先修正
	# SELinux 上下文重试一次，仍失败中止请截图反馈。
	if [ "$(getprop_safe sys.boot_completed)" = "1" ]; then
		_ver="$(run_bounded 5 "$MODPATH/AppOpt" -v 2>/dev/null)"; _vrc=$?
		if [ "$_vrc" = "0" ] && [ -n "$_ver" ]; then
			ui_print "- 守护进程自检: 可执行 ✓ ($_ver)"
		else
			chcon u:object_r:system_file:s0 "$MODPATH/AppOpt" 2>/dev/null
			_ver="$(run_bounded 5 "$MODPATH/AppOpt" -v 2>/dev/null)"; _vrc=$?
			if [ "$_vrc" = "0" ] && [ -n "$_ver" ]; then
				ui_print "- 守护进程自检: 修正 SELinux 上下文后可执行 ✓ ($_ver)"
			else
				ui_print "! 守护进程自检失败: 二进制无法执行(架构/权限/SELinux), 安装中止请截图反馈"
				abort "********************************************"
			fi
		fi
	else
		ui_print "- 非运行中安装, 跳过守护进程自检(重启后 service.sh 启动)"
	fi
}

format_cpu_ranges() {
	[ -z "$(printf '%s' "$1" | tr -d ' ')" ] && { cat /sys/devices/system/cpu/present; return; }
	awk -v input="$1" 'BEGIN {
		n = split(input, arr, /[[:space:]]+/)
		j = 0
		for (i = 1; i <= n; i++) {
			if (arr[i] != "" && !seen[arr[i]]++) 
				nums[++j] = arr[i] + 0
		}
		n = j
		if (!n) exit
		for (i = 1; i < n; i++) {
			min = i
			for (j = i + 1; j <= n; j++)
				if (nums[j] < nums[min]) min = j
			if (min != i) {
				t = nums[i]
				nums[i] = nums[min]
				nums[min] = t
			}
		}
		start = last = nums[1]
		for (i = 2; i <= n; i++) {
			if (nums[i] == last + 1) {
				last = nums[i]
				continue
			}
			printf "%s%s", sep, (start == last ? start : start "-" last)
			sep = ","
			start = last = nums[i]
		}
		printf "%s", sep
		printf (start == last ? start : start "-" last)
	}'
}
sorted_groups=$(
	for policy in /sys/devices/system/cpu/cpufreq/policy*; do
		[ -d "$policy" ] || continue
		cpus=$(cat "$policy/related_cpus" 2>/dev/null)
		freq=$(cat "$policy/cpuinfo_max_freq" 2>/dev/null)
		[ -z "$cpus" ] || [ -z "$freq" ] && continue
		echo "$freq:$cpus"
	done | sort -n -t: -k1,1 | awk -F: '
	$1 == prev { cores = cores " " $2; next }
	prev != "" { print prev ":" cores; cores = "" }
	{ prev = $1; cores = $2 }
	END { if (prev != "") print prev ":" cores }'
)
eval "$(echo "$sorted_groups" | awk -F: '
BEGIN {
	e_core = ""; p_core = ""; hp_core = ""
	e_core_freq = 0; p_core_freq = 0; hp_core_freq = 0
	total_groups = 0
}
{
	freq_arr[NR] = $1
	cpus_arr[NR] = $2
	total_groups = NR
}
END {
	if (total_groups == 0) {
		print "e_core=\"\"; e_core_freq=0; p_core=\"\"; p_core_freq=0; hp_core=\"\"; hp_core_freq=0; total_groups=0;"
		exit
	}
	e_core = cpus_arr[1]
	e_core_freq = freq_arr[1]
	if (total_groups >= 2) {
		hp_core = cpus_arr[total_groups]
		hp_core_freq = freq_arr[total_groups]
	}
	if (total_groups >= 3) {
		p_core = ""
		p_core_freq = 0
		for (i = 2; i < total_groups; i++) {
			p_core = p_core (p_core == "" ? "" : " ") cpus_arr[i]
			if (freq_arr[i] > p_core_freq) p_core_freq = freq_arr[i]
		}
	}
	printf "e_core=\"%s\"; e_core_freq=%d; ", e_core, e_core_freq
	printf "p_core=\"%s\"; p_core_freq=%d; ", p_core, p_core_freq
	printf "hp_core=\"%s\"; hp_core_freq=%d; ", hp_core, hp_core_freq
	printf "total_groups=%d;", total_groups
}')"
all_core="$(cat /sys/devices/system/cpu/present)"
module_instructions() {
	ui_print "********************************************"
	ui_print "线程规则配置文件路径为："
	ui_print "/data/adb/modules/AppOpt_Jixin/applist.conf"
	ui_print "------------------------------------------"
	ui_print "修改与添加规则无需重启，即时生效"
	ui_print "********************************************"
	cores=$(for cpus in /sys/devices/system/cpu/cpufreq/*/related_cpus; do 
		[ -f "$cpus" ] && cat "$cpus" | wc -w
	done | paste -sd+)
	ui_print "当前$(getprop_safe ro.soc.model)设备为$(nproc)核CPU，规格是：$cores"
	ui_print "可用CPU范围：$all_core"
	ui_print "------------------------------------------"
	[ -n "$e_core" ] && echo "$(format_cpu_ranges "$e_core") 为能效小核，频率最高$((e_core_freq/1000)) MHz"
	[ "$total_groups" -ge 3 ] && [ -n "$p_core" ] && echo "$(format_cpu_ranges "$p_core") 为性能中核，频率最高$((p_core_freq/1000)) MHz"
	[ "$total_groups" -ge 2 ] && [ -n "$hp_core" ] && echo "$(format_cpu_ranges "$hp_core") 为高性能大核，频率最高$((hp_core_freq/1000)) MHz"
	ui_print "------------------------------------------"
	ui_print "applist.conf 规则写法示例："
	ui_print "------------------------------------------"
	if [ -n "$all_core" ]; then
		ui_print "允许安卓 '图形显示组件 '调用所有核心："
		ui_print "surfaceflinger=$all_core"
		ui_print "------------------------------------------"
	fi
	if [ -n "$hp_core" ]; then
		ui_print "单独将'图形显示组件'渲染引擎线程绑定到大核："
		ui_print "surfaceflinger{RenderEngine}=$(format_cpu_ranges "$hp_core")"
		ui_print "------------------------------------------"
	fi
	if [ -n "$e_core" ]; then
		ui_print "将 '微信' 主进程绑定能效小核："
		ui_print "com.tencent.mm=$(format_cpu_ranges "$e_core")"
		ui_print "------------------------------------------"
	fi
	if [ -n "$e_core" ]; then
		ui_print "将 '微信' 消息推送子进程绑定能效小核："
		ui_print "com.tencent.mm:push=$(format_cpu_ranges "$e_core")"
		ui_print "------------------------------------------"
	fi
	if [ -n "$hp_core" ]; then
		ui_print "将 '系统界面' 渲染线程绑定到性能大核："
		ui_print "com.android.systemui{RenderThread}=$(format_cpu_ranges "$hp_core")"
		ui_print "------------------------------------------"
	fi
	ui_print "更多规则使用说明请参考："
	ui_print "http://AppOpt.suto.top"
	ui_print "------------------------------------------"
	ui_print "********************************************"
}
copy_default_rules() {
	# 覆盖安装保留旧规则与设置。旧模块目录优先按安装路径推导
	# （modules_update/<id> 对应 modules/<id>），推导不到再用固定路径。
	OLD_DIR=""
	case "$MODPATH" in
		*/modules_update/*)
			OLD_DIR="${MODPATH%%/modules_update/*}/modules/${MODPATH##*/}"
			;;
	esac
	if [ -z "$OLD_DIR" ] || [ ! -d "$OLD_DIR" ]; then
		OLD_DIR="/data/adb/modules/AppOpt_Jixin"
	fi
	# .bak 残留清理（旧版本留下的备份文件不带进新包）
	rm -f "$MODPATH/applist.conf.bak" "$MODPATH/gamelist.prop.bak" "$MODPATH/AppOpt.json.bak" 2>/dev/null
	# 与旧目录是同一目录（直接装进 modules）时无需复制
	[ "$OLD_DIR" = "$MODPATH" ] && return 0
	# 旧 applist.conf 非空才保留；包内新规则另存 applist.conf.new 供对照，
	# 不再用 .bak 名。旧文件为空/损坏时用包内新规则。
	if [ -s "$OLD_DIR/applist.conf" ]; then
		if mv "$MODPATH/applist.conf" "$MODPATH/applist.conf.new" 2>/dev/null && \
		   cp "$OLD_DIR/applist.conf" "$MODPATH/applist.conf" 2>/dev/null && [ -s "$MODPATH/applist.conf" ]; then
			ui_print "- 已保留旧 applist.conf（新规则另存 applist.conf.new）"
		else
			[ -s "$MODPATH/applist.conf" ] || mv "$MODPATH/applist.conf.new" "$MODPATH/applist.conf" 2>/dev/null
			ui_print "! 旧 applist.conf 保留失败，已改用包内新规则"
		fi
	elif [ -e "$OLD_DIR/applist.conf" ]; then
		ui_print "! 旧 applist.conf 为空，已改用包内新规则"
	fi
	# 旧日志迁移：根目录优先，根目录不存在才收 runtime，避免重复合并
	for _ln in AppOpt.log AppOpt.log.1; do
		# 旧日志超限只迁移尾部 256KB，避免刷屏大日志拖慢安装
		if [ -f "$OLD_DIR/$_ln" ]; then
			tail -c 262144 "$OLD_DIR/$_ln" >> "$MODPATH/$_ln" 2>/dev/null
		elif [ -f "$OLD_DIR/runtime/$_ln" ]; then
			tail -c 262144 "$OLD_DIR/runtime/$_ln" >> "$MODPATH/$_ln" 2>/dev/null
		fi
		[ -f "$MODPATH/$_ln" ] && chmod 600 "$MODPATH/$_ln" 2>/dev/null
	done
	# token 迁移到暂存目录：立即启动的新守护与 WebUI/action 同一 token
	if [ -f "$OLD_DIR/runtime/.web_token" ]; then
		mkdir -p "$MODPATH/runtime" 2>/dev/null
		cp "$OLD_DIR/runtime/.web_token" "$MODPATH/runtime/.web_token" 2>/dev/null && \
			chmod 700 "$MODPATH/runtime" 2>/dev/null && \
			chmod 600 "$MODPATH/runtime/.web_token" 2>/dev/null
	fi
	# 旧 AppOpt.json 含 { 才视为格式大致正常并保留，否则不用旧的，
	# 守护首次运行会生成默认设置。
	if [ -f "$OLD_DIR/AppOpt.json" ]; then
		if grep -q '{' "$OLD_DIR/AppOpt.json" 2>/dev/null; then
			if cp "$OLD_DIR/AppOpt.json" "$MODPATH/AppOpt.json" 2>/dev/null; then
				ui_print "- 已保留旧 AppOpt.json 设置"
			else
				ui_print "! 旧 AppOpt.json 保留失败，将使用默认设置"
			fi
		else
			ui_print "! 旧 AppOpt.json 格式异常，未保留（将使用默认设置）"
		fi
	fi
}
# ---------- 运行模式选择：默认 / asoul（音量键） ----------
# 约定（守护按此对齐）：选择存 $MODPATH/AppOpt.json 的字符串字段
# "run_mode": "default"（默认模式，全部线程）| "asoul"（asoul 模式，
# 只保留日常线程）。json 不存在/为空/无 { 时
# 创建最小 json {"run_mode": ...}；已有 json 只改 mode 字段、其余设置
# 原样保留。旧值 "daily" 与旧版 webui_settings.prop 的 dailymode=on
# 读时迁移为 asoul。音量+ = 默认，音量- = asoul；10 秒超时或无
# getevent 时保持当前模式（首次安装当前为默认），不阻塞安装。
# action.sh 显示/切换用同一套读写逻辑，两处改动须同步。
CMD_LINE=""
_CMDLINE_TIMEOUT=""
cmdline_of() {
	CMD_LINE=""
	[ -n "$1" ] && [ -r "$1" ] || return 1
	if [ -z "$_CMDLINE_TIMEOUT" ]; then
		if command -v timeout >/dev/null 2>&1; then _CMDLINE_TIMEOUT=1; else _CMDLINE_TIMEOUT=0; fi
	fi
	if [ "$_CMDLINE_TIMEOUT" = "1" ]; then
		# 路径作参数传内层 sh：打开+读取都在 timeout 管辖内，
		# 目标进程退出竞态卡死时最多约 2 秒被强杀，不占核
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
proc_is_zombie() {
	_st=""; IFS= read -r _st < "/proc/$1/stat" 2>/dev/null || return 1
	_rest="${_st##*) }"
	[ "${_rest%% *}" = "Z" ]
}
pid_gone() { ! pid_alive "$1" || proc_is_zombie "$1"; }

# 读 json 的 mode 字符串：输出 default|asoul，无/非法输出空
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
# 写 json 的 mode 字段（原子替换，失败返回非零不假报成功）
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

# 音量键选择：返回 0=音量+，1=音量-，2=超时/无按键
# 5 轮 x 2 秒 = 10 秒（原 60 秒干等是安装慢主因，模式事后
# 可用 action 随时切换，不必在安装时久等）；VOLKEY_* 仅供测试注入
mode_choose_volkey() {
	_tries=0
	_tries_max=${VOLKEY_TRIES:-5}
	case "$_tries_max" in ''|*[!0-9]*|0) _tries_max=5 ;; esac
	_wait=${VOLKEY_WAIT:-2}
	case "$_wait" in ''|*[!0-9]*) _wait=2 ;; esac
	while [ "$_tries" -lt "$_tries_max" ]; do
		_tries=$((_tries+1))
		_evf="${MODPATH}/.volkey.tmp.$$"
		getevent -c 1 > "$_evf" 2>/dev/null &
		_gpid=$!
		proc_starttime "$_gpid"; _gstart="$PROC_START"
		# 细粒度等待：按键一到 getevent 即退出，不再睡满整轮才判定
		_slices=$((_wait * 5)); _si=0
		while [ "$_si" -lt "$_slices" ]; do
			pid_alive "$_gpid" || break
			sleep 0.2; _si=$((_si+1))
		done
		if ! pid_gone "$_gpid" && { [ -z "$_gstart" ] || { proc_starttime "$_gpid" && [ "$PROC_START" = "$_gstart" ]; }; }; then
			cmdline_of "/proc/$_gpid/cmdline"; case "$CMD_LINE" in *getevent*) kill "$_gpid" 2>/dev/null ;; esac
		fi
		# 有界等待：getevent 不响应 TERM 时旧版 wait 无限卡安装；
		# 超时 KILL 复验身份，仍不退也不陪卡（孤儿至多吃一个按键事件）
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

choose_run_mode_install() {
	# 当前模式：新目录 json（覆盖安装已保留旧设置）→ 旧目录 json
	# → 旧版 dailymode 开关 → 默认
	_cur="$(read_run_mode_json "$MODPATH/AppOpt.json")"
	if [ -z "$_cur" ] && [ -n "$OLD_DIR" ]; then
		_cur="$(read_run_mode_json "$OLD_DIR/AppOpt.json")"
	fi
	if [ -z "$_cur" ]; then
		for _pf in "$OLD_DIR/webui_settings.prop" "/data/adb/modules/AppOpt_Jixin/webui_settings.prop" "$MODPATH/webui_settings.prop"; do
			[ -f "$_pf" ] || continue
			_dm="$(sed -n 's/^dailymode=//p' "$_pf" 2>/dev/null | tail -n 1 | tr -d ' \r')"
			case "$_dm" in
				on) _cur="asoul"; break ;;
				off) _cur="default"; break ;;
			esac
		done
	fi
	[ -n "$_cur" ] || _cur="default"
	_cur_name="$(run_mode_name "$_cur")"
	ui_print "********************************************"
	ui_print "请选择运行模式（音量键选择）："
	ui_print "  音量+ : 默认模式（全部线程）"
	ui_print "  音量- : asoul 模式（只保留日常线程）"
	ui_print "10 秒内无操作保持当前模式（首次安装为默认模式，事后可用 action 切换）"
	ui_print "当前模式：${_cur_name}模式"
	_sel="$_cur"; _how="keep"
	if [ "$(getprop_safe sys.boot_completed)" != "1" ]; then
		_how="notool"
	elif ! command -v getevent >/dev/null 2>&1; then
		_how="notool"
	else
		mode_choose_volkey
		_vk=$?
		case "$_vk" in
			0) _sel="default"; _how="choose" ;;
			1) _sel="asoul"; _how="choose" ;;
			*) _sel="$_cur"; _how="timeout" ;;
		esac
	fi
	_sel_name="$(run_mode_name "$_sel")"
	if write_run_mode_json "$MODPATH/AppOpt.json" "$_sel"; then
		case "$_how" in
			choose) ui_print "- 已选择：${_sel_name}模式" ;;
			timeout) ui_print "- 未检测到按键，保持当前模式：${_sel_name}模式" ;;
			*) ui_print "- 未检测到按键工具，保持当前模式：${_sel_name}模式" ;;
		esac
	else
		ui_print "! 模式写入 AppOpt.json 失败，未能保存选择，保持原设置"
	fi
	ui_print "********************************************"
}

# ---------- 用户检查：设备信息 / 冲突检测 / 设置保留 / description / 立即启动 / 安装清理 ----------
# 以下用户检查语义参考 src252 自有实现搬入适配（Rust 守护/
# AppOpt.json/asoul 文案），拓扑复用上方已算好的
# e_core/p_core/hp_core 与 format_cpu_ranges，不重复探测。
# 与旧 C 守护绑定的已删功能检查不搬。
getprop_safe() {
	command -v getprop >/dev/null 2>&1 && run_bounded 2 getprop "$1" 2>/dev/null
}
device_name_get() {
	# v252 机型识别：各品牌营销名优先，最后回退 model
	for _p in ro.vendor.oplus.market.name ro.product.marketname \
		ro.vivo.internet.name ro.config.marketing_name \
		ro.product.display ro.vendor.product.ztename \
		ro.lge.petname ro.boot.vendor.lge.petname \
		ro.product.model; do
		_v="$(getprop_safe "$_p")"
		[ -n "$_v" ] && { echo "$_v"; return; }
	done
	# 全量属性里找 *.market.name / *.market_name（v252 口径）
	if command -v getprop >/dev/null 2>&1; then
		_v="$(run_bounded 3 getprop 2>/dev/null | sed -n '/\.market[._]\{0,1\}name\]/{s/.*: \[\(.*\)\]/\1/;/./{p;q}}')"
		[ -n "$_v" ] && { echo "$_v"; return; }
	fi
	echo "未知机型"
}
soc_name_get() {
	# v252 处理器识别：soc.model → 全量 *.soc_model → platform
	# → 全量 *.platform → hardware
	for _p in ro.soc.model; do
		_v="$(getprop_safe "$_p")"
		[ -n "$_v" ] && { echo "$_v"; return; }
	done
	if command -v getprop >/dev/null 2>&1; then
		_v="$(run_bounded 3 getprop 2>/dev/null | sed -n -E '/ro\.(system|vendor|product|odm|system_ext).*\.soc_model\]/{s/.*: \[(.*)\]/\1/;/./{p;q}}')"
		[ -n "$_v" ] && { echo "$_v"; return; }
	fi
	for _p in ro.board.platform; do
		_v="$(getprop_safe "$_p")"
		[ -n "$_v" ] && { echo "$_v"; return; }
	done
	if command -v getprop >/dev/null 2>&1; then
		_v="$(run_bounded 3 getprop 2>/dev/null | sed -n -E '/ro\.(system|vendor|product|odm|system_ext).*\.platform\]/{s/.*: \[(.*)\]/\1/;/./{p;q}}')"
		[ -n "$_v" ] && { echo "$_v"; return; }
	fi
	_v="$(getprop_safe ro.hardware)"
	[ -n "$_v" ] && { echo "$_v"; return; }
	echo "未知处理器"
}
# 内存/Swap（MB）：一次读 /proc/meminfo 取四项（v252 口径）
mem_info_str() {
	awk '/^MemTotal:/{mt=int($2/1024)} /^MemAvailable:/{ma=int($2/1024)}
		/^SwapTotal:/{st=int($2/1024)} /^SwapFree:/{sf=int($2/1024)}
		END{ if (mt) printf "运存: %dMB 已用: %dMB 可用: %dMB\n- Swap: %dMB 剩余: %dMB", mt, mt-ma, ma, st, sf }' \
		/proc/meminfo 2>/dev/null
}
# root 管理器识别（v252 搬入）：APatch/KernelSU/Magisk Lite/
# Alpha/Delta/Kitsune Mask/自定义后缀/Official/非三者
root_manager_str() {
	if [ -n "$APATCH_VER_CODE" ]; then
		echo "APatch◎${APATCH_VER_CODE}"; return
	elif [ -n "$KSU_KERNEL_VER_CODE" ]; then
		echo "KernelSU◎${KSU_KERNEL_VER_CODE}"; return
	fi
	_util="${APPOPT_UTIL_FUNCTIONS:-/data/adb/magisk/util_functions.sh}"
	if [ -f "$_util" ] && grep -q lite_modules "$_util" 2>/dev/null; then
		echo "Magisk Lite◎${MAGISK_VER_CODE}"
	elif [ -z "$MAGISK_VER_CODE" ] || [ "$MAGISK_VER_CODE" = "0" ]; then
		echo "非 Magisk/KSU/APatch ……"
	else
		case "$MAGISK_VER" in
			*alpha) echo "Magisk Alpha◎${MAGISK_VER_CODE}" ;;
			*delta) echo "Magisk Delta◎${MAGISK_VER_CODE}" ;;
			*kitsune) echo "Kitsune Mask◎${MAGISK_VER_CODE}" ;;
			*-*) echo "Magisk $(printf '%s' "${MAGISK_VER##*-}" | tr '[:lower:]' '[:upper:]')◎${MAGISK_VER_CODE}" ;;
			*) echo "Magisk Official◎${MAGISK_VER_CODE}" ;;
		esac
	fi
}
_core_count() { set -- $1; echo $#; }
topology_str() {
	_t=""
	[ -n "$e_core" ] && _t="$(_core_count "$e_core")"
	[ "$total_groups" -ge 3 ] && [ -n "$p_core" ] && _t="${_t}+$(_core_count "$p_core")"
	[ "$total_groups" -ge 2 ] && [ -n "$hp_core" ] && _t="${_t}+$(_core_count "$hp_core")"
	[ -n "$_t" ] && echo "$_t" || echo "$(nproc 2>/dev/null)核"
}
show_device_info() {
	_h="$(date +%H 2>/dev/null)"
	case "$_h" in
		0[0-4]|19|2[0-3]) _greet="晚上好" ;;
		0[5-9]|1[0-1]) _greet="早上好" ;;
		1[2-3]) _greet="中午好" ;;
		1[4-8]) _greet="下午好" ;;
		*) _greet="您好" ;;
	esac
	# 只用设备名问好，不读账号/第三方应用隐私数据（v252 口径）
	_dev_name="$(getprop_safe persist.sys.device_name)"
	[ -n "$_dev_name" ] || _dev_name="用户"
	ui_print "********************************************"
	ui_print "- ${_greet}, 尊敬的 ${_dev_name} ……"
	_brand="$(getprop_safe ro.product.brand)"
	[ -n "$_brand" ] && ui_print "- 品牌: ${_brand}"
	_device="$(getprop_safe ro.product.device)"
	[ -n "$_device" ] && ui_print "- 代号: ${_device}"
	ui_print "- 机型: $(device_name_get)"
	_android="$(getprop_safe ro.build.version.release)"
	ui_print "- 安卓: ${_android:-未知} / 内核 $(uname -r 2>/dev/null)"
	# ROM 版本（v252 搬入）：HyperOS/MIUI/ColorOS(oplusrom)
	if [ -n "$(getprop_safe ro.mi.os.version.name)" ]; then
		ui_print "- HyperOS: $(getprop_safe ro.mi.os.version.name) - $(getprop_safe ro.mi.os.version.incremental)"
	elif [ -n "$(getprop_safe ro.miui.ui.version.name)" ]; then
		ui_print "- MIUI: $(getprop_safe ro.miui.ui.version.name) - $(getprop_safe ro.build.version.incremental)"
	fi
	_rom_ver="$(getprop_safe ro.build.version.oplusrom)"
	[ -n "$_rom_ver" ] || _rom_ver="$(getprop_safe ro.build.version.oplusrom.display)"
	[ -n "$_rom_ver" ] || _rom_ver="$(getprop_safe ro.oplus.version)"
	[ -n "$_rom_ver" ] && ui_print "- 系统版本: ${_rom_ver} - $(getprop_safe ro.build.version.ota)"
	_mem_str="$(mem_info_str)"
	[ -n "$_mem_str" ] && ui_print "- ${_mem_str}"
	ui_print "- 处理器: $(soc_name_get)（拓扑 $(topology_str)，可用CPU $all_core，架构 ${ARCH:-未知}）"
	[ -n "$e_core" ] && ui_print "  · 小核 $(format_cpu_ranges "$e_core")，最高 $((e_core_freq/1000)) MHz"
	[ "$total_groups" -ge 3 ] && [ -n "$p_core" ] && ui_print "  · 中核 $(format_cpu_ranges "$p_core")，最高 $((p_core_freq/1000)) MHz"
	[ "$total_groups" -ge 2 ] && [ -n "$hp_core" ] && ui_print "  · 大核 $(format_cpu_ranges "$hp_core")，最高 $((hp_core_freq/1000)) MHz"
	ui_print "- 当前环境: $(root_manager_str)"
}
# 冲突程序运行检测（v252 搬入适配）：同类程序（CuDaemon/uperf/
# 非本模块的 AppOpt）正在运行时警告。自家守护（含旧版/暂存区
# 路径与 AppOpt-ebpf）不算冲突，避免覆盖安装误报。
check_program_running() {
	command -v pgrep >/dev/null 2>&1 || return 0
	_progs="$(run_bounded 5 pgrep -lf "AppOpt|CuDaemon|uperf" 2>/dev/null)"
	[ -n "$_progs" ] || return 0
	_others=""
	_old_ifs="$IFS"; IFS='
'
	for _line in $_progs; do
		case "$_line" in
			"$$ "*|*customize.sh*|*"/AppOpt_Jixin/service.sh"*|*"/AppOpt_Jixin/Scripts/control.sh"*|*pgrep*) continue ;;
			*"/AppOpt_Jixin/AppOpt"*|*"/AppOpt_Jixin/AppOpt-ebpf"*) continue ;;
			"$MODPATH/AppOpt"*|*" $MODPATH/AppOpt"*) continue ;;
		esac
		[ -n "$OLD_DIR" ] && case "$_line" in *"$OLD_DIR/AppOpt"*) continue ;; esac
		# 行内须真含冲突程序名（防祖先 shell 命令行含字样被截断误报）
		case "$_line" in *CuDaemon*|*uperf*|*AppOpt*) ;; *) continue ;; esac
		_others="${_others}${_others:+
}- ${_line}"
	done
	IFS="$_old_ifs"
	if [ -n "$_others" ]; then
		ui_print "- 注意: 可能有其他相同程序影响模块运行"
		ui_print "$_others"
	fi
}
# 冲突检测：原版 id=AppOpt 为硬冲突（双守护抢绑核，阻止启动提示）；
# thread_opt 警告；asoul_affinity_opt 提示共存可能重复绑核。
# 已禁用/待卸载的模块不算冲突。只警告不中止安装（原版逻辑不动）。
CONFLICT_BLOCK=0
check_module_conflicts() {
	_root="${APPOPT_MODULES_ROOT:-/data/adb/modules}"
	_found=0
	_seen_ids=" "
	for _base in "$_root" "${_root}_update"; do
		[ -d "$_base" ] || continue
		for _dir in "$_base"/*; do
			[ -f "$_dir/module.prop" ] || continue
			[ "$_dir" = "$MODPATH" ] && continue
			_id="$(grep_prop id "$_dir/module.prop")"
			case "$_id" in
				AppOpt|thread_opt|asoul_affinity_opt) ;;
				*) continue ;;
			esac
			[ -e "$_dir/disable" ] && continue
			[ -e "$_dir/remove" ] && continue
			case "$_seen_ids" in *" $_id "*) continue ;; esac
			_seen_ids="${_seen_ids}${_id} "
			_found=1
			_name="$(grep_prop name "$_dir/module.prop")"
			_author="$(grep_prop author "$_dir/module.prop")"
			if [ "$_id" = "AppOpt" ]; then
				CONFLICT_BLOCK=1
				ui_print "! 检测到原版模块（id=AppOpt）：${_name}（作者 ${_author}，路径 ${_dir}）"
				ui_print "! 与本模块双守护会抢绑核，请先卸载或禁用其中一个再重启"
			elif [ "$_id" = "asoul_affinity_opt" ]; then
				ui_print "- 检测到 AsoulOpt 模块：${_name}（作者 ${_author}，路径 ${_dir}），共存可能重复绑核，请留意"
			else
				ui_print "- 检测到可能冲突的线程模块：${_name}（作者 ${_author}，路径 ${_dir}）"
			fi
		done
	done
	[ "$_found" = "0" ] && ui_print "- 未发现冲突模块"
}
# 设置保留：applist.conf / AppOpt.json / run_mode 已由
# copy_default_rules 与音量键选择保留；此处再保留旧 gamelist.prop
# 并迁移旧 applist.prop 规则，包内新文件另存 .new 供对照。
# 旧 webui_settings.prop 的 C 守护开关不保留（仅 dailymode
# 已在音量键选择时迁移为 run_mode=asoul）。

# 已删规则组清理：显示合成/system_server/surfaceflinger/内核线程
# 规则钳制显示管线致掉帧，包内已删；覆盖升级保留旧配置时
# 同步删掉这几组（含组注释），其余用户规则不动。
strip_removed_rules() {
	_f="$MODPATH/applist.conf"
	[ -s "$_f" ] || return 0
	grep -Eq '^(vendor\.qti\.hardware\.display\.composer-service|system_server|surfaceflinger|kswapd[01]|mmcqd/[01]|jbd2/)[{=*]' "$_f" 2>/dev/null || return 0
	_tmp="$_f.strip.tmp"
	if awk '
		/^#/ { buf = buf $0 "\n"; next }
		/^(vendor\.qti\.hardware\.display\.composer-service|system_server|surfaceflinger|kswapd[01]|mmcqd\/[01]|jbd2\/)[{=*]/ { buf = ""; next }
		/^$/ && !started { buf = ""; next }
		{ started = 1; printf "%s", buf; buf = ""; print }
		END { printf "%s", buf }
	' "$_f" > "$_tmp" 2>/dev/null && [ -s "$_tmp" ]; then
		mv "$_tmp" "$_f" 2>/dev/null && chmod 600 "$_f" 2>/dev/null
		ui_print "- 已清理旧配置中已删的系统/显示规则组"
	else
		rm -f "$_tmp" 2>/dev/null
	fi
}

# 配置卡顿优化迁移：覆盖升级保留旧配置时同步放宽前台关键
# 线程（Render/hwui/mali/动画/主线程上 p+hp、解码上 p、
# Binder 不只小核、包级 0-5 放宽 0-6、窄绑 3-4/3-5 放宽
# 3-6），后台 GC/池/推送等省电规则不动；幂等可重复跑。
optimize_rules_config() {
	_f="$MODPATH/applist.conf"
	[ -s "$_f" ] || return 0
	_tmp="$_f.opt.tmp"
	if awk '
		/^#/ || /^$/ || !/=/ { print; next }
		{
		  eq = index($0, "="); lhs = substr($0, 1, eq - 1); val = substr($0, eq + 1)
		  semi = index(val, ";"); mods = ""
		  if (semi > 0) { mods = substr(val, semi); core = substr(val, 1, semi - 1) } else core = val
		  new = core
		  if (lhs ~ /^(com\.miui\.home|com\.android\.systemui)/ && core == "p-core") new = "p-core,hp-core"
		  else if (lhs ~ /^(com\.miui\.home|com\.android\.systemui)\{Binder:/) new = "p-core,hp-core"
		  else if (lhs ~ /^(com\.miui\.home|com\.android\.systemui)$/ && (core == "0-6" || core == "0-5")) new = "all-core"
		  else if (mods == "" && lhs ~ /\{(RenderThread|hwuiTask\*|mali-\*|\*Anim\*|DefaultDispatch|main|launcher-loader)\}/) new = "p-core,hp-core"
		  else if (core == "e-core" && lhs ~ /\{(\*Decode\*|decode|glide-\*|\*decode\*)\}/) new = "p-core"
		  else if (core == "e-core" && lhs ~ /inder/) new = "e-core,p-core"
		  else if (lhs !~ /\{/ && (core == "0-5" || core == "0-2,3-5")) new = "0-6"
		  else if (mods == "" && lhs ~ /\{/ && (core == "3-5" || core == "3-4")) new = "3-6"
		  else if (mods == "" && lhs ~ /\{/ && core == "0-2,3-5") new = "0-6"
		  print lhs "=" new mods
		}
	' "$_f" > "$_tmp" 2>/dev/null && [ -s "$_tmp" ]; then
		if cmp -s "$_tmp" "$_f"; then rm -f "$_tmp"
		else mv "$_tmp" "$_f" 2>/dev/null && chmod 600 "$_f" 2>/dev/null && ui_print "- 已优化旧配置前台线程绑核（修卡顿）"; fi
	else
		rm -f "$_tmp" 2>/dev/null
	fi
}

# 升级合并新规则：旧 conf 整份保留时，把包内新规则中缺失的
# LHS 追加进去（旧值优先不覆盖），新游戏规则不再只躺在
# applist.conf.new 里不生效；gamelist 同理补缺失条目。幂等。
merge_missing_rules() {
	_f="$MODPATH/applist.conf"; _new="$MODPATH/applist.conf.new"
	if [ -s "$_f" ] && [ -s "$_new" ]; then
		_tmp="$_f.merge.tmp"
		if awk '
			FNR==NR { if ($0 ~ /=/) { split($0,a,"="); have[a[1]]=1 } next }
			/^#/ || /^$/ { buf = buf $0 "\n"; next }
			/=/{ split($0,a,"="); if (!(a[1] in have)) { printf "%s", buf; print; n++ } buf=""; next }
			{ buf="" }
			END { }
		' "$_f" "$_new" > "$_tmp" 2>/dev/null && [ -s "$_tmp" ]; then
			printf '\n# 升级合并的新规则\n' >> "$_f"
			cat "$_tmp" >> "$_f" && chmod 600 "$_f" 2>/dev/null
			ui_print "- 已合并包内新增规则到旧配置（旧值优先）"
		fi
		rm -f "$_tmp" 2>/dev/null
	fi
	_g="$MODPATH/gamelist.prop"; _gnew="$MODPATH/gamelist.prop.new"
	if [ -s "$_g" ] && [ -s "$_gnew" ]; then
		while IFS= read -r _line; do
			case "$_line" in ''|'#'*) continue;; esac
			grep -qxF "$_line" "$_g" 2>/dev/null || printf '%s\n' "$_line" >> "$_g"
		done < "$_gnew"
	fi
}

preserve_extra_settings() {
	strip_removed_rules
	optimize_rules_config
	[ -n "$OLD_DIR" ] && [ "$OLD_DIR" != "$MODPATH" ] || return 0
	# 旧版（v252 及以前）生效规则在 applist.prop，本版守护只读
	# applist.conf：旧 conf 已保留时以 conf 为准（v252 亦 conf
	# 优先）；无旧 conf 而旧 prop 有真实规则时迁移为 conf，
	# 包内新规则另存 applist.conf.new。加密包桩/空文件不迁移。
	if [ ! -s "$OLD_DIR/applist.conf" ] && [ -s "$OLD_DIR/applist.prop" ]; then
		if grep -q 'AppOpt-stub\|加密包桩' "$OLD_DIR/applist.prop" 2>/dev/null; then
			ui_print "! 旧 applist.prop 为加密包桩，已改用包内新规则"
		elif cmp -s "$OLD_DIR/applist.prop" "$MODPATH/applist.conf" 2>/dev/null; then
			:
		elif [ -f "$MODPATH/applist.conf" ]; then
			mv "$MODPATH/applist.conf" "$MODPATH/applist.conf.new" 2>/dev/null
			if cp "$OLD_DIR/applist.prop" "$MODPATH/applist.conf" 2>/dev/null; then
				chmod 600 "$MODPATH/applist.conf" 2>/dev/null
				ui_print "- 已保留旧 applist.prop 规则并迁移为 applist.conf（新规则另存 applist.conf.new）"
			else
				mv "$MODPATH/applist.conf.new" "$MODPATH/applist.conf" 2>/dev/null
				ui_print "! 旧 applist.prop 规则保留失败，已改用包内新规则"
			fi
		fi
	fi
	strip_removed_rules
	optimize_rules_config
	merge_missing_rules
	if [ -s "$OLD_DIR/gamelist.prop" ]; then
		if cmp -s "$OLD_DIR/gamelist.prop" "$MODPATH/gamelist.prop" 2>/dev/null; then
			:
		elif [ -f "$MODPATH/gamelist.prop" ]; then
			mv "$MODPATH/gamelist.prop" "$MODPATH/gamelist.prop.new" 2>/dev/null
			if cp "$OLD_DIR/gamelist.prop" "$MODPATH/gamelist.prop" 2>/dev/null; then
				chmod 600 "$MODPATH/gamelist.prop" 2>/dev/null
				ui_print "- 已保留旧 gamelist.prop（新名单另存 gamelist.prop.new）"
			else
				mv "$MODPATH/gamelist.prop.new" "$MODPATH/gamelist.prop" 2>/dev/null
				ui_print "! 旧 gamelist.prop 保留失败，已改用包内新名单"
			fi
		fi
	elif [ -e "$OLD_DIR/gamelist.prop" ]; then
		ui_print "! 旧 gamelist.prop 为空，已改用包内新名单"
	fi
	merge_missing_rules
}
# description 改写：设备/处理器/拓扑打头，原描述保留在后
rewrite_description() {
	_file="$MODPATH/module.prop"
	[ -f "$_file" ] || return 0
	_old="$(grep_prop description "$_file" | tr -d '\r')"
	case "$_old" in
		设备:*"| 处理器:"*)
			_old="${_old#*| 处理器:}"
			_old="${_old#*|}"
			_old="$(printf '%s' "$_old" | sed 's/^[[:space:]]*//')"
			;;
	esac
	_dev="$(device_name_get | tr '|\r' '/ ')"
	_soc="$(soc_name_get | tr '|\r' '/ ')"
	_new="设备: ${_dev} | 处理器: ${_soc} ($(topology_str))"
	[ -n "$_old" ] && _new="${_new} | ${_old}"
	_tmp="${_file}.tmp.$$"
	if awk -v D="$_new" 'BEGIN{done=0}
		/^description=/ && !done { print "description=" D; done=1; next }
		{ print }
		END { if (!done) print "description=" D }' "$_file" > "$_tmp" 2>/dev/null \
		&& grep -q '^description=设备:' "$_tmp" 2>/dev/null; then
		mv -f "$_tmp" "$_file" 2>/dev/null && ui_print "- description 已更新：${_new}" || rm -f "$_tmp"
	else
		rm -f "$_tmp"
		ui_print "! description 更新失败，保持原描述"
	fi
}
# ---------- 立即启动（v252 搬入适配 Rust 守护） ----------
# 运行中安装免重启：先停旧进程守护（防它拉回旧 C 守护）与自家
# 旧守护（身份校验：exe 或 cmdline 首参为 */AppOpt_Jixin/AppOpt
# 或新旧模块目录的 AppOpt，他人同名进程不认不杀），确认退出后
# 经本版 service.sh 拉起新守护（其自带单实例锁/pid/日志轮转/
# 禁用判定），轮询 pid 文件并校验身份后才报已启动。旧守护退
# 不掉则不启动新的，避免双守护。禁用/待卸载/原版冲突不启动；
# 非运行中（recovery）安装只提示重启后启动。
is_own_appopt_pid() {
	case "$1" in ''|*[!0-9]*) return 1 ;; esac
	[ -d "/proc/$1" ] || return 1
	_exe="$(readlink "/proc/$1/exe" 2>/dev/null)"
	case "$_exe" in
		"$MODPATH/AppOpt"|"$MODPATH/AppOpt-ebpf"|*/AppOpt_Jixin/AppOpt|*/AppOpt_Jixin/AppOpt-ebpf) return 0 ;;
		# 覆盖安装后旧守护 exe 已被替换，readlink 带 " (deleted)" 后缀也要认
		*/AppOpt_Jixin/AppOpt" (deleted)"|*/AppOpt_Jixin/AppOpt-ebpf" (deleted)") return 0 ;;
	esac
	[ -n "$OLD_DIR" ] && { [ "$_exe" = "$OLD_DIR/AppOpt" ] || [ "$_exe" = "$OLD_DIR/AppOpt-ebpf" ] \
		|| [ "$_exe" = "$OLD_DIR/AppOpt (deleted)" ] || [ "$_exe" = "$OLD_DIR/AppOpt-ebpf (deleted)" ]; } && return 0
	cmdline_of "/proc/$1/cmdline" || return 1
	# shellcheck disable=SC2086
	set -- $CMD_LINE
	case "${1:-}" in
		"$MODPATH/AppOpt"|*/AppOpt_Jixin/AppOpt) return 0 ;;
	esac
	[ -n "$OLD_DIR" ] && [ "${1:-}" = "$OLD_DIR/AppOpt" ] && return 0
	# 解释器启动形态（脚本守护/测试桩）：第二参为守护路径
	case "${2:-}" in
		"$MODPATH/AppOpt"|*/AppOpt_Jixin/AppOpt) return 0 ;;
	esac
	[ -n "$OLD_DIR" ] && [ "${2:-}" = "$OLD_DIR/AppOpt" ]
}
own_appopt_pids() {
	_found_pids=" "
	for _d in /proc/[0-9]*; do
		[ -d "$_d" ] || continue
		_comm="$(cat "$_d/comm" 2>/dev/null)"
		case "$_comm" in AppOpt|AppOpt-ebpf) ;; *) continue ;; esac
		_pid="${_d#/proc/}"
		[ "$_pid" = "$$" ] && continue
		if is_own_appopt_pid "$_pid"; then
			case "$_found_pids" in *" $_pid "*) ;; *) _found_pids="${_found_pids}${_pid} "; echo "$_pid" ;; esac
		fi
	done
	for _pf in "$MODPATH/runtime/AppOpt.pid" "$MODPATH/runtime/appopt.pid" \
		"$OLD_DIR/runtime/AppOpt.pid" "$OLD_DIR/runtime/appopt.pid" \
		"$OLD_DIR/.appopt.pid"; do
		[ -n "$OLD_DIR" ] || case "$_pf" in "$MODPATH"*) ;; *) continue ;; esac
		_pid=""; [ -f "$_pf" ] && IFS= read -r _pid < "$_pf" 2>/dev/null
		case "$_pid" in ''|*[!0-9]*) continue ;; esac
		case "$_found_pids" in *" $_pid "*) continue ;; esac
		if is_own_appopt_pid "$_pid"; then
			_found_pids="${_found_pids}${_pid} "; echo "$_pid"
		fi
	done
}
stop_own_appopt_all() {
	_pids="$(own_appopt_pids)"
	[ -n "$_pids" ] || return 0
	for _pid in $_pids; do kill "$_pid" 2>/dev/null; done
	_i=0
	while [ "$_i" -lt 10 ]; do
		_alive=""
		for _pid in $_pids; do
			is_own_appopt_pid "$_pid" && _alive="${_alive} ${_pid}"
		done
		[ -z "$_alive" ] && return 0
		sleep 0.1; _i=$((_i+1))
	done
	for _pid in $_alive; do
		# KILL 前复验身份，防 pid 复用误杀
		is_own_appopt_pid "$_pid" && kill -9 "$_pid" 2>/dev/null
	done
	# KILL 后轮询确认退出（旧守护刷日志/收尾慢时不误判退不掉）
	_i=0
	while [ "$_i" -lt 10 ]; do
		_still=""
		for _pid in $_alive; do
			is_own_appopt_pid "$_pid" && _still="${_still} ${_pid}"
		done
		[ -z "$_still" ] && return 0
		sleep 0.2; _i=$((_i+1))
	done
	return 1
}
stop_old_procguard() {
	_marks=""
	# pgrep 快路径：一次匹配，避免逐个 sh 进程读 cmdline 拖慢安装
	if command -v pgrep >/dev/null 2>&1; then
		for _pid in $(run_bounded 5 pgrep -f 'AppOpt_Jixin/service\.sh.*--(procguard|guard|watchdog)' 2>/dev/null); do
			[ "$_pid" = "$$" ] && continue
			proc_starttime "$_pid"
			_marks="${_marks} ${_pid}:${PROC_START}"
		done
	else
	for _d in /proc/[0-9]*; do
		[ -d "$_d" ] || continue
		_comm="$(cat "$_d/comm" 2>/dev/null)"
		[ "$_comm" = "sh" ] || continue
		_pid="${_d#/proc/}"
		[ "$_pid" = "$$" ] && continue
		cmdline_of "$_d/cmdline"
		case "$CMD_LINE" in
			*AppOpt_Jixin/service.sh*--procguard*|*AppOpt_Jixin/service.sh*--guard*|*AppOpt_Jixin/service.sh*--watchdog*) ;;
			*) continue ;;
		esac
		proc_starttime "$_pid"
		_marks="${_marks} ${_pid}:${PROC_START}"
	done
	fi
	[ -n "$_marks" ] || return 0
	for _m in $_marks; do kill "${_m%%:*}" 2>/dev/null; done
	_i=0
	while [ "$_i" -lt 8 ]; do
		_alive=""
		for _m in $_marks; do
			_pid="${_m%%:*}"; _start="${_m#*:}"
			if pid_alive "$_pid" && { [ -z "$_start" ] || { proc_starttime "$_pid" && [ "$PROC_START" = "$_start" ]; }; }; then
				_alive="${_alive} ${_m}"
			fi
		done
		[ -z "$_alive" ] && return 0
		sleep 0.2; _i=$((_i+1))
	done
	for _m in $_alive; do
		_pid="${_m%%:*}"; _start="${_m#*:}"
		cmdline_of "/proc/$_pid/cmdline"
		case "$CMD_LINE" in
			*service.sh*--procguard*|*service.sh*--guard*|*service.sh*--watchdog*)
				if [ -z "$_start" ] || { proc_starttime "$_pid" && [ "$PROC_START" = "$_start" ]; }; then
					kill -9 "$_pid" 2>/dev/null
				fi ;;
		esac
	done
	_i=0
	while [ "$_i" -lt 10 ]; do
		_still=""
		for _m in $_alive; do
			_pid="${_m%%:*}"; _start="${_m#*:}"
			if pid_alive "$_pid" && { [ -z "$_start" ] || { proc_starttime "$_pid" && [ "$PROC_START" = "$_start" ]; }; }; then
				_still="${_still} ${_m}"
			fi
		done
		[ -z "$_still" ] && return 0
		sleep 0.2; _i=$((_i+1))
	done
	return 1
}
# 清残留锁（v252 搬入适配本版锁名/格式）：只删 owner 已死或
# pid 非法的 .service.lock/.control.lock，存活持有者一律保留。
# 删残留锁目录：mv 原子搬走后复查 owner 仍已死才删，
# 防校验与删除之间锁被新持有者重建时误删（双持锁竞态）
remove_stale_lock_dir() {
	_ld="$1"
	_trash="${_ld}.steal.$$"
	rm -rf "$_trash" 2>/dev/null
	mv "$_ld" "$_trash" 2>/dev/null || return 0
	_towner=""
	[ -f "${_trash}/pid" ] && IFS= read -r _towner < "${_trash}/pid" 2>/dev/null
	[ -n "$_towner" ] || { [ -f "${_trash}/owner" ] && IFS= read -r _towner < "${_trash}/owner" 2>/dev/null; }
	_tpid="${_towner%%-*}"; _tstart=""
	case "$_towner" in *-*) _tstart="${_towner#*-}" ;; esac
	case "$_tpid" in
		''|*[!0-9]*) rm -rf "$_trash" 2>/dev/null ;;
		*)
			if ! pid_alive "$_tpid"; then
				rm -rf "$_trash" 2>/dev/null
			elif [ -n "$_tstart" ]; then
				proc_starttime "$_tpid"
				if [ "$PROC_START" != "$_tstart" ]; then
					rm -rf "$_trash" 2>/dev/null
				else
					[ -d "$_ld" ] || mv "$_trash" "$_ld" 2>/dev/null
					rm -rf "$_trash" 2>/dev/null
				fi
			else
				[ -d "$_ld" ] || mv "$_trash" "$_ld" 2>/dev/null
				rm -rf "$_trash" 2>/dev/null
			fi
			;;
	esac
}
cleanup_stale_locks() {
	for _ld in "$MODPATH/runtime/.service.lock" "$MODPATH/runtime/.control.lock" \
		"$OLD_DIR/runtime/.service.lock" "$OLD_DIR/runtime/.control.lock" \
		"$OLD_DIR/runtime/control.lock" "$OLD_DIR/runtime/procguard.lock"; do
		[ -n "$OLD_DIR" ] || case "$_ld" in "$MODPATH"*) ;; *) continue ;; esac
		[ -d "$_ld" ] || continue
		_owner=""
		[ -f "$_ld/pid" ] && IFS= read -r _owner < "$_ld/pid" 2>/dev/null
		[ -n "$_owner" ] || { [ -f "$_ld/owner" ] && IFS= read -r _owner < "$_ld/owner" 2>/dev/null; }
		_lpid="${_owner%%-*}"; _lstart=""
		case "$_owner" in *-*) _lstart="${_owner#*-}" ;; esac
		case "$_lpid" in
			''|*[!0-9]*)
				# 空 owner 可能是刚建锁未写 pid：目录够旧才删
				[ -n "$(find "$_ld" -maxdepth 0 -mmin +1 2>/dev/null)" ] && remove_stale_lock_dir "$_ld"
				;;
			*)
				if ! pid_alive "$_lpid"; then
					remove_stale_lock_dir "$_ld"
				elif [ -n "$_lstart" ]; then
					proc_starttime "$_lpid"
					[ "$PROC_START" != "$_lstart" ] && remove_stale_lock_dir "$_ld"
				fi
				;;
		esac
	done
}
# 停旧看护（v254）：看护会把死了的守护自动拉起，覆盖安装停旧
# 守护前必须先停旧看护，否则它会把旧守护拉回来与新守护抢端口/
# 绑核。身份认 .logtrim.pid 的 pid-starttime（旧版纯 pid 回退
# cmdline 含 AppOpt_Jixin/service.sh），pid 复用不误杀。
stop_old_keeper() {
	_marks=""
	for _tf in "$MODPATH/runtime/.logtrim.pid" "$OLD_DIR/runtime/.logtrim.pid"; do
		[ -n "$OLD_DIR" ] || case "$_tf" in "$MODPATH"*) ;; *) continue ;; esac
		_owner=""; [ -f "$_tf" ] && IFS= read -r _owner < "$_tf" 2>/dev/null
		_pid="${_owner%%-*}"; _start=""
		case "$_owner" in *-*) _start="${_owner#*-}" ;; esac
		case "$_pid" in ''|*[!0-9]*) continue ;; esac
		[ "$_pid" = "$$" ] && continue
		pid_alive "$_pid" || continue
		if [ -n "$_start" ]; then
			proc_starttime "$_pid"
			[ "$PROC_START" = "$_start" ] || continue
		else
			cmdline_of "/proc/$_pid/cmdline"
			case "$CMD_LINE" in *AppOpt_Jixin/service.sh*) ;; *) continue ;; esac
			proc_starttime "$_pid"; _start="$PROC_START"
		fi
		case " $_marks " in *" ${_pid}:${_start} "*) ;; *) _marks="${_marks} ${_pid}:${_start}" ;; esac
	done
	[ -n "$_marks" ] || return 0
	for _m in $_marks; do kill "${_m%%:*}" 2>/dev/null; done
	_i=0
	while [ "$_i" -lt 10 ]; do
		_alive=""
		for _m in $_marks; do
			_pid="${_m%%:*}"; _start="${_m#*:}"
			if pid_alive "$_pid" && { [ -z "$_start" ] || { proc_starttime "$_pid" && [ "$PROC_START" = "$_start" ]; }; }; then
				_alive="${_alive} ${_m}"
			fi
		done
		[ -z "$_alive" ] && return 0
		sleep 0.2; _i=$((_i+1))
	done
	for _m in $_alive; do
		_pid="${_m%%:*}"; _start="${_m#*:}"
		if [ -z "$_start" ] || { proc_starttime "$_pid" && [ "$PROC_START" = "$_start" ]; }; then
			kill -9 "$_pid" 2>/dev/null
		fi
	done
	_i=0
	while [ "$_i" -lt 10 ]; do
		_still=""
		for _m in $_alive; do
			_pid="${_m%%:*}"; _start="${_m#*:}"
			if pid_alive "$_pid" && { [ -z "$_start" ] || { proc_starttime "$_pid" && [ "$PROC_START" = "$_start" ]; }; }; then
				_still="${_still} ${_m}"
			fi
		done
		[ -z "$_still" ] && return 0
		sleep 0.2; _i=$((_i+1))
	done
	return 1
}
# 停旧 service.sh 运行者（看护本体 cmdline 也是 service.sh、看护
# 拉起中的 service 子进程、并发手动启动）：只停看护 pid 文件时，
# pid 文件丢失的看护或其已拉起的 service 孤儿会在停完旧守护后
# 把旧守护拉回来与新守护双跑。身份认参数精确等于自家 service.sh
# 路径（sh/timeout 形态），逐个记 starttime，KILL 前复验。
service_runner_marks() {
	for _d in /proc/[0-9]*; do
		[ -d "$_d" ] || continue
		_pid="${_d#/proc/}"
		[ "$_pid" = "$$" ] && continue
		_comm="$(cat "${_d}/comm" 2>/dev/null)"
		case "$_comm" in sh|bash|mksh|ash|timeout) ;; *) continue ;; esac
		cmdline_of "${_d}/cmdline" || continue
		_hit=0
		for _arg in $CMD_LINE; do
			case "$_arg" in
				"$MODPATH/service.sh"|*/AppOpt_Jixin/service.sh) _hit=1 ;;
			esac
			[ -n "$OLD_DIR" ] && [ "$_arg" = "$OLD_DIR/service.sh" ] && _hit=1
		done
		[ "$_hit" = "1" ] || continue
		proc_starttime "$_pid"
		echo "${_pid}:${PROC_START}"
	done
}
stop_old_service_runners() {
	_marks="$(service_runner_marks)"
	[ -n "$_marks" ] || return 0
	for _m in $_marks; do kill "${_m%%:*}" 2>/dev/null; done
	_i=0
	while [ "$_i" -lt 10 ]; do
		_alive=""
		for _m in $_marks; do
			_pid="${_m%%:*}"; _start="${_m#*:}"
			if ! pid_gone "$_pid" && { [ -z "$_start" ] || { proc_starttime "$_pid" && [ "$PROC_START" = "$_start" ]; }; }; then
				_alive="${_alive} ${_m}"
			fi
		done
		[ -z "$_alive" ] && return 0
		sleep 0.2; _i=$((_i + 1))
	done
	for _m in $_alive; do
		_pid="${_m%%:*}"; _start="${_m#*:}"
		if { [ -z "$_start" ] || { proc_starttime "$_pid" && [ "$PROC_START" = "$_start" ]; }; }; then
			kill -9 "$_pid" 2>/dev/null
		fi
	done
	_i=0
	while [ "$_i" -lt 10 ]; do
		_still=""
		for _m in $_alive; do
			_pid="${_m%%:*}"; _start="${_m#*:}"
			if ! pid_gone "$_pid" && { [ -z "$_start" ] || { proc_starttime "$_pid" && [ "$PROC_START" = "$_start" ]; }; }; then
				_still="${_still} ${_m}"
			fi
		done
		[ -z "$_still" ] && return 0
		sleep 0.2; _i=$((_i + 1))
	done
	return 1
}
immediate_start() {
	# 覆盖安装默认启用：安装器会把旧模块的 disable/remove 标记带到
	# 新包，覆盖刷入即视为重新启用，清掉标记免管理器提示未启用；
	# 原版模块冲突仍不启动（双守护抢绑核），且与禁用分开提示
	if [ -e "$MODPATH/disable" ] || [ -e "$MODPATH/remove" ] \
		|| { [ -n "$OLD_DIR" ] && [ "$OLD_DIR" != "$MODPATH" ] \
			&& grep -q '^id=AppOpt_Jixin[[:space:]]*$' "$OLD_DIR/module.prop" 2>/dev/null \
			&& { [ -e "$OLD_DIR/disable" ] || [ -e "$OLD_DIR/remove" ]; }; }; then
		rm -f "$MODPATH/disable" "$MODPATH/remove" 2>/dev/null
		[ -n "$OLD_DIR" ] && [ "$OLD_DIR" != "$MODPATH" ] \
			&& rm -f "$OLD_DIR/disable" "$OLD_DIR/remove" 2>/dev/null
		ui_print "- 覆盖安装默认启用（已清除禁用/待卸载标记）"
	fi
	if [ "$CONFLICT_BLOCK" = "1" ]; then
		ui_print "- 原版模块(id=AppOpt)冲突, 不立即启动(卸载或禁用原版后重启生效)"
		return 0
	fi
	# APPOPT_SKIP_IMMEDIATE_START 仅供测试注入
	if [ "$APPOPT_SKIP_IMMEDIATE_START" = "1" ]; then
		ui_print "- 已跳过立即启动, 重启后守护自动启动生效"
		return 0
	fi
	if [ "$(getprop_safe sys.boot_completed)" != "1" ]; then
		ui_print "- 重启后守护自动启动生效"
		return 0
	fi
	ui_print "- 系统运行中,立即启动 AppOpt……"
	if ! stop_old_keeper; then
		ui_print "- ⚠ 旧看护未能退出, 未立即启动新进程, 重启后生效"
		return 0
	fi
	if ! stop_old_procguard; then
		ui_print "- ⚠ 旧进程守护未能退出, 未立即启动新进程, 重启后生效"
		return 0
	fi
	if ! stop_old_service_runners; then
		ui_print "- ⚠ 旧 service/看护子进程未能退出, 未立即启动新进程, 重启后生效"
		return 0
	fi
	if ! stop_own_appopt_all; then
		ui_print "- ⚠ 旧 AppOpt 守护进程未能退出, 未立即启动新进程, 重启后生效"
		return 0
	fi
	chmod 755 "$MODPATH/AppOpt" "$MODPATH/service.sh" 2>/dev/null
	# 启动尝试（最多两次）：旧守护刚停时端口/锁/残留 pid 可能让首启
	# 失败，清理后重试一次；成功判定多路（新旧目录 pid 文件+全表扫描
	# 自家守护），service 落到旧目录时也不误报未启动。
	# 启动器存活判定必须认僵尸：后台 service 退出后是本 shell 的
	# 僵尸子进程，/proc 仍在，旧版 pid_alive 恒真、每轮干等满
	# 轮询；反之启动器还活着（等锁/扫描慢）时绝不能判失败重试，
	# 否则 stop_own 会杀掉刚拉起的守护、第二轮与第一轮竞态。
	_ipid=""; _attempt=0; _web_ok=0
	while [ "$_attempt" -lt 2 ] && [ -z "$_ipid" ]; do
		_attempt=$((_attempt+1))
		cleanup_stale_locks
		rm -f "$MODPATH/runtime/AppOpt.pid" 2>/dev/null
		[ -n "$OLD_DIR" ] && rm -f "$OLD_DIR/runtime/AppOpt.pid" 2>/dev/null
		# setsid 脱离安装进程上下文，安装结束后守护仍存活；
		# service 输出并入 AppOpt.log，启动失败原因可查
		if command -v setsid >/dev/null 2>&1; then
			setsid sh "$MODPATH/service.sh" >> "$MODPATH/AppOpt.log" 2>&1 < /dev/null &
		else
			nohup sh "$MODPATH/service.sh" >> "$MODPATH/AppOpt.log" 2>&1 < /dev/null &
		fi
		_launcher=$!
		proc_starttime "$_launcher"; _launcher_start="$PROC_START"
		_i=0
		while [ "$_i" -lt 150 ]; do
			for _pf in "$MODPATH/runtime/AppOpt.pid" "$OLD_DIR/runtime/AppOpt.pid"; do
				[ -n "$OLD_DIR" ] || case "$_pf" in "$MODPATH"*) ;; *) continue ;; esac
				_cand=""
				[ -f "$_pf" ] && IFS= read -r _cand < "$_pf" 2>/dev/null
				if [ -n "$_cand" ] && is_own_appopt_pid "$_cand"; then
					_ipid="$_cand"; break
				fi
			done
			[ -n "$_ipid" ] && break
			# 每约 1 秒全表扫描兜底（pid 文件写在别处/被清时）
			if [ $((_i % 10)) -eq 9 ]; then
				for _cand in $(own_appopt_pids); do
					[ "$(cat "/proc/$_cand/comm" 2>/dev/null)" = "AppOpt" ] || continue
					_ipid="$_cand"; break
				done
				[ -n "$_ipid" ] && break
			fi
			# service 已退出（僵尸也算）且约 0.5 秒仍无守护 pid：
			# 首启已失败，不再轮询，立刻清残留重试
			if [ "$_i" -ge 5 ] && pid_gone "$_launcher"; then
				break
			fi
			sleep 0.1; _i=$((_i+1))
		done
		if [ -n "$_ipid" ]; then
			# 等 service 走完 Web 监听校验再判成功（至多约 3 秒），
			# 并确认守护不是启动即退
			_i=0
			while [ "$_i" -lt 30 ] && ! pid_gone "$_launcher"; do sleep 0.1; _i=$((_i + 1)); done
			is_own_appopt_pid "$_ipid" || _ipid=""
		fi
		if [ -z "$_ipid" ]; then
			# 重试/放弃前启动器必须先退干净：还活着说明它可能正要
			# 拉起守护，此时 stop_own/清锁/删 pid 文件都会与它竞态。
			# 等满轮询仍不退则 TERM/KILL 启动器（守护是 nohup 子
			# 进程，不随 service shell 死；随后 stop_own 一并清）。
			if ! pid_gone "$_launcher"; then
				kill "$_launcher" 2>/dev/null
				_i=0
				while [ "$_i" -lt 20 ] && ! pid_gone "$_launcher"; do sleep 0.1; _i=$((_i + 1)); done
				if ! pid_gone "$_launcher" && { [ -z "$_launcher_start" ] || { proc_starttime "$_launcher" && [ "$PROC_START" = "$_launcher_start" ]; }; }; then
					kill -9 "$_launcher" 2>/dev/null
				fi
			fi
			pid_gone "$_launcher" && wait "$_launcher" 2>/dev/null
			[ "$_attempt" -lt 2 ] && stop_own_appopt_all >/dev/null 2>&1
		else
			pid_gone "$_launcher" && wait "$_launcher" 2>/dev/null
		fi
	done
	if [ -n "$_ipid" ]; then
		# Web 真监听才报完全成功：守护活着但 8889 被占/未监听时
		# WebUI 仍打不开，旧版只看 pid 就报 ✅ 是假成功
		_inodes="$(awk '$2 ~ /:22B9$/ && $4 == "0A" { print $10 }' /proc/net/tcp /proc/net/tcp6 2>/dev/null)"
		for _ino in $_inodes; do
			for _fd in "/proc/${_ipid}/fd/"*; do
				[ "$(readlink "$_fd" 2>/dev/null)" = "socket:[${_ino}]" ] && _web_ok=1
			done
		done
		if [ "$_web_ok" = "1" ]; then
			ui_print "- ✅ AppOpt 已启动 [PID: ${_ipid}],无需重启"
		else
			ui_print "- ⚠ AppOpt 守护已启动 [PID: ${_ipid}] 但 Web 端口 8889 未监听, 守护将自动重试绑定, 也可查看 AppOpt.log"
		fi
	else
		ui_print "- ⚠ AppOpt 未立即启动, 重启后自动启动生效, 也可查看 AppOpt.log"
	fi
}
# ---------- 安装清理（v252 搬入适配） ----------
install_cleanup() {
	mkdir -p "$MODPATH/runtime" 2>/dev/null
	chmod 700 "$MODPATH/runtime" 2>/dev/null
	# 敏感配置 0600（v252 口径：原全目录 0644 世界可读）
	for _cf in AppOpt.json applist.conf gamelist.prop; do
		[ -f "$MODPATH/$_cf" ] && chmod 600 "$MODPATH/$_cf" 2>/dev/null
	done
	# set_perm_recursive 全目录 0644 会把日志与 web token 也放宽，
	# 这里收回（token 靠 runtime 0700 兜底，日志在模块根目录）
	for _cf in AppOpt.log AppOpt.log.1 runtime/.web_token; do
		[ -f "$MODPATH/$_cf" ] && chmod 600 "$MODPATH/$_cf" 2>/dev/null
	done
	# 历代备份产物与临时残留（只清模块目录，不动用户导出备份）
	rm -f "$MODPATH/applist.conf.bak" "$MODPATH/gamelist.prop.bak" "$MODPATH/AppOpt.json.bak" "$MODPATH"/*.bak231 "$MODPATH"/*.bak235 \
		"$MODPATH"/*.bak236 "$MODPATH"/*.bak237 "$MODPATH"/*.bak238 \
		"$MODPATH"/*.bak239 "$MODPATH"/*.bak241 "$MODPATH"/*.bak242 \
		"$MODPATH"/*.bak243 "$MODPATH"/*.bak-asoul \
		"$MODPATH"/.volkey.tmp.* "$MODPATH"/.defrules.tmp.* \
		"$MODPATH"/*.matsnap.* "$MODPATH"/applist.conf.tmp* \
		"$MODPATH"/gamelist.prop.tmp* "$MODPATH"/AppOpt.json.tmp* \
		"$MODPATH/daemon_heartbeat" 2>/dev/null
	rm -rf "$MODPATH/runtime/runtime" 2>/dev/null
	cleanup_stale_locks
	# 清管理器 WebView 缓存（v252 搬入）：缓存会让页面继续
	# 显示旧版页面；只删缓存目录，不动管理器数据/设置。
	_data_root="${APPOPT_DATA_ROOT:-/data}"
	for _mgr in me.weishu.kernelsu me.bmax.apatch com.topjohnwu.magisk io.github.vvb2060.magisk; do
		for _cd in "$_data_root/user/0/${_mgr}/cache/WebView" \
			"$_data_root/user/0/${_mgr}/cache/webview" \
			"$_data_root/data/${_mgr}/cache/WebView" \
			"$_data_root/data/${_mgr}/cache/webview" \
			"$_data_root/user/0/${_mgr}/app_webview/Default/HTTP Cache" \
			"$_data_root/user/0/${_mgr}/app_webview/Default/Cache" \
			"$_data_root/user/0/${_mgr}/app_webview/Default/GPUCache"; do
			[ -d "$_cd" ] && rm -rf "$_cd" 2>/dev/null
		done
	done
	ui_print "- 安装清理完成（残留备份/临时文件/管理器缓存）"
}
# 安装后简化（v252 搬入）：删运行时用不上的文件。LICENSE 文档、
# 本地 update.json 模板（管理器按 module.prop 的 updateJson
# 远程拉取）、customize.sh 本身。覆盖升级时新包重新带齐。
final_cleanup_files() {
	rm -f "$MODPATH/LICENSE" "$MODPATH/update.json" "$MODPATH/customize.sh" 2>/dev/null
}
install_complete_banner() {
	ui_print ""
	ui_print "********************************************"
	ui_print " 安装完成!"
	ui_print " · 线程规则修改后自动热重载,立即生效"
	ui_print "********************************************"
	ui_print ""
}
# 早期用户检查：设备/处理器/root 环境/冲突（架构选择之前，
# 与 v252 主流程顺序一致；OLD_DIR 已由 copy_default_rules 定好）
customize_checks_early() {
	show_device_info
	check_program_running
	check_module_conflicts
}
customize_extras() {
	preserve_extra_settings
	rewrite_description
	choose_run_mode_install
	install_cleanup
	immediate_start
	install_complete_banner
}

check_magisk_version
check_required_files
copy_default_rules
customize_checks_early
extract_bin
module_instructions
set_perm_recursive "$MODPATH" 0 0 0755 0644
# 脚本与二进制逐个 set_perm（通配符塞进一个参数不会展开，旧写法无效）
for _f in "$MODPATH"/*.sh "$MODPATH/Scripts/control.sh" "$MODPATH/AppOpt" "$MODPATH/AppOpt-ebpf"; do
	[ -f "$_f" ] && set_perm "$_f" 0 2000 0755 u:object_r:magisk_file:s0
done
customize_extras
final_cleanup_files
