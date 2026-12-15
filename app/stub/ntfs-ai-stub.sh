#!/bin/bash
# Stand-in for the ntfs-ai CLI: prints the frozen JSON samples. Touches no drive.
# NTFS_AI_STUB: one (default) | opened | protected | empty | two | fail | cancel
# NTFS_AI_STUB_HEALTH: ok (default) | journal_pending   NTFS_AI_STUB_UNDO: number of undo lines
[ "$1" = "--json" ] && shift
cmd="$1"; shift
mode="${NTFS_AI_STUB:-one}"
DEV='"device":"/dev/disk4s1","label":"OLD PC","size_bytes":500107862016,"size":"500.1 GB","fs":"ntfs"'
UU='"uuid":"0F0F0F0F-0000-4000-8000-000000000001","serial":null,"serial_status":"needs_sudo","protected":false'
case "$mode:$cmd" in
  fail:*|cancel:admin|cancel:open)
    if [ "$mode" = cancel ]; then
      echo '{"ok":false,"command":"admin","messages":[],"code":"cancelled","message":"Password dialog closed.","error":"cancelled"}'
    else
      echo '{"ok":false,"command":"admin","messages":[],"code":"needs_password","message":"A password is needed.","fix":"Try again and enter your Mac password.","error":"needs_password"}'
    fi
    exit 1;;
esac
case "$cmd" in
  drives)
    case "$mode" in
      empty) e='' ;;
      opened) e="{$DEV,\"mounted_at\":null,\"read_only\":null,$UU,\"opened_at\":\"/Volumes/OLD PC\",\"opened_writable\":false}" ;;
      protected) e="{$DEV,\"mounted_at\":\"/Volumes/OLD PC\",\"read_only\":true,$UU,\"opened_at\":null,\"opened_writable\":null},{\"device\":\"/dev/disk0s2\",\"label\":\"Mac Disk\",\"size_bytes\":1,\"size\":\"1.0 TB\",\"fs\":\"ntfs\",\"mounted_at\":null,\"read_only\":null,\"uuid\":null,\"serial\":null,\"serial_status\":null,\"protected\":true,\"opened_at\":null,\"opened_writable\":null}" ;;
      two) e="{$DEV,\"mounted_at\":\"/Volumes/OLD PC\",\"read_only\":true,$UU,\"opened_at\":null,\"opened_writable\":null},{\"device\":\"/dev/disk5s1\",\"label\":\"Photos\",\"size_bytes\":1,\"size\":\"2.0 TB\",\"fs\":\"ntfs\",\"mounted_at\":null,\"read_only\":null,\"uuid\":\"AA\",\"serial\":null,\"serial_status\":null,\"protected\":false,\"opened_at\":null,\"opened_writable\":null}" ;;
      *) e="{$DEV,\"mounted_at\":\"/Volumes/OLD PC\",\"read_only\":true,$UU,\"opened_at\":null,\"opened_writable\":null}" ;;
    esac
    echo "{\"ok\":true,\"command\":\"drives\",\"messages\":[\"stub\"],\"entries\":[$e]}";;
  open) echo '{"ok":true,"command":"open","messages":["opened"]}';;
  autostart) echo '{"ok":true,"command":"autostart","messages":["removed"]}';;
  admin)
    sub="$1"
    case "$sub" in
      health) st="${NTFS_AI_STUB_HEALTH:-ok}"
        echo "{\"ok\":true,\"command\":\"admin\",\"messages\":[],\"entries\":[{\"action\":\"health\",\"device\":\"/dev/disk4s1\",\"label\":\"OLD PC\",\"serial\":\"1A2B3C4D5E6F7081\",\"size_bytes\":500107862016,\"free_bytes\":120034123776,\"state\":\"$st\",\"problems\":[],\"windows_ready\":true,\"undo_lines\":${NTFS_AI_STUB_UNDO:-0}}]}";;
      repair) echo '{"ok":true,"command":"admin","messages":[],"entries":[{"action":"repair","device":"/dev/disk4s1","undo_file":"/tmp/x.undo","state":"ok"}]}';;
      undo) echo '{"ok":true,"command":"admin","messages":[],"entries":[{"action":"undo","device":"/dev/disk4s1","lines":12}]}';;
      eject) echo '{"ok":true,"command":"admin","messages":[],"entries":[{"action":"eject","device":"/dev/disk4s1","safe_to_unplug":true}]}';;
    esac;;
esac
