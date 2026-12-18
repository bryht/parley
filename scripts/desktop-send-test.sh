#!/usr/bin/env bash
# 桌面原型端到端发信测试（Gmail 模拟服务）：同步 → 在写信框输入 → 点“发送” →
# 用 IMAP 检查“已发送”里出现了带正确线程信息和收件人的回信。
# 需要 Linux、Xvfb、xdotool、curl，并已构建 parley-mock、parley、parley-desktop。
#   xvfb-run -a -s "-screen 0 1280x820x24" scripts/desktop-send-test.sh
set -euo pipefail

BIN="${BIN:-target/debug}"
WORK="$(mktemp -d)"
PORTS=(21143 21025 28901)
cleanup() {
  if [[ -n ${APP:-} ]]; then kill "$APP" 2>/dev/null || true; fi
  if [[ -n ${MOCK:-} ]]; then kill "$MOCK" 2>/dev/null || true; fi
  rm -rf "$WORK"
}
trap cleanup EXIT

export PARLEY_GMAIL_APP_PASSWORD="abcd efgh ijkl mnop"
export PARLEY_CONFIG_DIR="$WORK/config"
IMAP="imap://127.0.0.1:${PORTS[0]}/%5BGmail%5D%2FSent%20Mail"
AUTH="lin@example.com:abcdefghijklmnop"

"$BIN/parley-mock" --mailbox samples --me lin@example.com \
  --imap-port "${PORTS[0]}" --smtp-port "${PORTS[1]}" --graph-port "${PORTS[2]}" >"$WORK/mock.log" 2>&1 &
MOCK=$!
sleep 1

"$BIN/parley" sync gmail --mock "127.0.0.1:${PORTS[0]}:${PORTS[1]}" --user lin@example.com --all --out "$WORK/mail" 2>&1 | grep 同步完成
echo "{\"kind\":\"gmail\",\"address\":\"lin@example.com\",\"mock\":\"127.0.0.1:${PORTS[0]}:${PORTS[1]}\",\"days\":0}" >"$WORK/account.json"

before="$(curl -s --noproxy '*' "$IMAP" -u "$AUTH" -X 'UID SEARCH ALL' | tr -d '\r')"

start_app() {
  "$BIN/parley-desktop" --mailbox "$WORK/mail" --account "$WORK/account.json" --my-name "Lin Chen" >"$WORK/app.log" 2>&1 &
  APP=$!
  WID="$(timeout 60 xdotool search --sync --onlyvisible --pid "$APP" --name '^Parley$' | head -1 || true)"
  if [ -z "$WID" ]; then
    echo "失败：60 秒内没有出现 Parley 窗口" >&2
    tail -20 "$WORK/app.log" >&2 || true
    exit 1
  fi
  # 原生窗口比 WebView 的首帧先出现。左侧 Mail 按钮画出后才开始输入。
  for _ in $(seq 1 60); do
    if import -window "$WID" -crop 75x50+0+0 +repage -format '%k' info: 2>/dev/null | awk 'END {exit !(NF && $1 > 12)}'; then
      xdotool windowfocus --sync "$WID"
      return
    fi
    sleep 1
  done
  echo "失败：窗口已出现，但邮件界面尚未绘制" >&2
  tail -20 "$WORK/app.log" >&2
  exit 1
}
start_app

check_drafts() {
  python3 - "$WORK/mail/reply-drafts.sqlite3" "$1" <<'PYSQL'
import pathlib, re, sqlite3, sys, time
path, stage = pathlib.Path(sys.argv[1]), sys.argv[2]
rows = []
for _ in range(50):
    if path.exists():
        with sqlite3.connect(path.as_uri() + "?mode=ro", uri=True) as db:
            if db.execute("SELECT 1 FROM sqlite_schema WHERE name='drafts'").fetchone():
                # 原生写信框把正文存成 <p>…</p>，WebView 存纯文本：只比较文字。
                rows = [(cc, re.sub(r"<[^>]+>", "", html).strip())
                        for cc, html in db.execute("SELECT cc, html FROM drafts")]
        first = any("casey@example.com" == cc and html == "Thursday at 3 pm works for me." for cc, html in rows)
        second = any(html == "Separate unfinished reply." for _, html in rows)
        if stage == "body" and any(html == "Thursday at 3 pm works for me" for _, html in rows):
            break
        if stage == "cc" and any(cc == "casey@example.co" and html == "Thursday at 3 pm works for me." for cc, html in rows):
            break
        if second and ((stage == "before" and first and len(rows) == 2) or
                       (stage == "after" and len(rows) == 1 and not first)):
            break
    time.sleep(.1)
else:
    sys.exit(f"本地草稿未达到预期状态：{stage}，实际记录：{rows}")
PYSQL
}

# 只浏览时回信面板收起：先点一下阅读区顶部的标题，再按 r 回复当前邮件。
# 写信框在右栏中部；“发送”在写信框下方，右栏底部。
xdotool mousemove --window "$WID" 450 30 click 1
sleep 0.5
xdotool key r
sleep 1
xdotool mousemove --window "$WID" 1075 500 click 1
sleep 0.5
xdotool type --delay 20 "Thursday at 3 pm works for me"
check_drafts body
xdotool key period
# 改写抄送，换对话并在另一封原信下留下不同的草稿。
xdotool mousemove --window "$WID" 1050 95 click 1 key ctrl+a
xdotool type --delay 20 "casey@example.co"
check_drafts cc
xdotool key m
# 左栏顶部依次是同步栏（邮箱名一行、写信和同步一行，约 78px）、搜索框和旗标筛选开关，第二个对话行在 y=254–310。
xdotool mousemove --window "$WID" 180 282 click 1
sleep 1
xdotool key r
sleep 1
xdotool mousemove --window "$WID" 1075 500 click 1
xdotool type --delay 20 "Separate unfinished reply."

check_drafts before
# 把两份草稿写入服务商；等待相应版本也在本地登记后再退出程序。
check_remote() {
  python3 - "$WORK/mail/reply-drafts.sqlite3" "${PORTS[0]}" "$1" <<'PYREMOTE'
import email, email.policy, imaplib, sqlite3, sys, time
path, port, stage = sys.argv[1:]
expected = {"Separate unfinished reply."}
if stage == "before":
    expected.add("Thursday at 3 pm works for me.")
for _ in range(35):
    with sqlite3.connect(path) as db:
        count = db.execute("SELECT count(*) FROM remote_drafts").fetchone()[0]
    if count == len(expected):
        with imaplib.IMAP4("127.0.0.1", int(port)) as imap:
            imap.login("lin@example.com", "abcdefghijklmnop")
            imap.select('"[Gmail]/Drafts"', readonly=True)
            bodies = set()
            for uid in imap.uid("SEARCH", None, "ALL")[1][0].split():
                response = imap.uid("FETCH", uid, "(BODY.PEEK[])")[1]
                raw = next(row[1] for row in response if isinstance(row, tuple))
                msg = email.message_from_bytes(raw, policy=email.policy.default)
                bodies.add(msg.get_body(preferencelist=("plain",)).get_content().strip())
            if bodies == expected:
                break
    time.sleep(1)
else:
    sys.exit(f"邮箱草稿箱未达到预期状态：{stage}")
PYREMOTE
}
# “同步”按钮在同步栏第二行的右端。
xdotool mousemove --window "$WID" 297 51 click 1
if ! check_remote before; then
  tail -30 "$WORK/app.log" >&2 || true
  exit 1
fi
kill "$APP"
wait "$APP" || true
start_app
# 重启后第一封原信的草稿应已恢复。直接点击发送即可验证正文和抄送。
xdotool mousemove --window "$WID" 935 790 click 1

for _ in $(seq 1 20); do
  after="$(curl -s --noproxy '*' "$IMAP" -u "$AUTH" -X 'UID SEARCH ALL' | tr -d '\r')"
  [ "$after" != "$before" ] && break
  sleep 1
done
last="$(echo "$after" | awk '{print $NF}')"
if [ "$after" = "$before" ] || [ -z "$last" ] || [ "$last" = "SEARCH" ]; then
  echo "失败：点击“发送”后“已发送”里没有新邮件" >&2
  tail -20 "$WORK/app.log" >&2 || true
  exit 1
fi
headers="$(curl -s --noproxy '*' "$IMAP;UID=$last" -u "$AUTH" | tr -d '\r')"
for want in "In-Reply-To: <maya-html-1@example.com>" "To: \"Maya Patel\" <maya@example.com>" "Cc: casey@example.com" "Thursday at 3 pm works for me."; do
  if ! grep -qF "$want" <<<"$headers"; then
    echo "失败：回信中缺少：$want" >&2
    echo "$headers" | head -20 >&2
    exit 1
  fi
done
check_drafts after
check_remote after
echo "通过：两份草稿写入 Gmail，重启后发出一份，另一份在本地和邮箱中均保留"
