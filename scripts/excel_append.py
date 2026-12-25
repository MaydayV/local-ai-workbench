#!/usr/bin/env python3
"""
Thin openpyxl 3.1.5 helper for appending and backfilling reimbursement ledger rows.

Reads JSON from stdin (or --input <path>), checks for Excel/WPS lock files
(~$<filename> / .~<filename>), preserves existing header styles, fonts, borders,
column widths, and A2 freeze pane, writes via a temp file + os.replace, and emits
JSON status to stdout.
"""

from __future__ import annotations

import argparse
import copy
import json
import math
import os
import sys
from pathlib import Path
from typing import Any

import openpyxl
from openpyxl.styles import Alignment, Border, Font, PatternFill, Side


BASE_COLUMNS = [
    "序号",
    "文件夹",
    "文件名",
    "发票代码",
    "发票号码",
    "开票日期",
    "购买方",
    "购买方税号",
    "销售方",
    "销售方税号",
    "项目内容",
    "金额",
    "备注",
]

EXTENDED_COLUMNS = [
    "凭证类型",
    "报销性质",
    "费用类型",
    "费用内容",
    "付款方式",
    "报销状态",
    "飞书审批单号",
    "原消息ID",
]

FIELD_ALIASES: dict[str, tuple[str, ...]] = {
    "序号": ("序号", "seq", "index"),
    "文件夹": ("文件夹", "target_folder", "folder"),
    "文件名": ("文件名", "filename", "file_name"),
    "发票代码": ("发票代码", "invoice_code"),
    "发票号码": ("发票号码", "invoice_number"),
    "开票日期": ("开票日期", "invoice_date"),
    "购买方": ("购买方", "buyer_name"),
    "购买方税号": ("购买方税号", "buyer_tax_id"),
    "销售方": ("销售方", "seller_name"),
    "销售方税号": ("销售方税号", "seller_tax_id"),
    "项目内容": ("项目内容", "item_content"),
    "金额": ("金额", "amount", "amount_yuan"),
    "备注": ("备注", "remarks"),
    "凭证类型": ("凭证类型", "doc_kind"),
    "报销性质": ("报销性质", "reimburse_mode"),
    "费用类型": ("费用类型", "expense_type"),
    "费用内容": ("费用内容", "expense_content"),
    "付款方式": ("付款方式", "payment_method"),
    "报销状态": ("报销状态", "status"),
    "飞书审批单号": ("飞书审批单号", "approval_instance_code"),
    "原消息ID": ("原消息ID", "source_msg_id"),
}

FORMULA_PREFIXES = ("=", "+", "-", "@", "\t", "\r")


def sanitize_excel_cell(val: Any) -> Any:
    """Prevent spreadsheet formula injection while leaving numeric types intact."""
    if not isinstance(val, str) or val == "":
        return val
    if val[0] in FORMULA_PREFIXES:
        return "'" + val
    stripped = val.lstrip(" \t\r\n")
    if stripped and stripped[0] in FORMULA_PREFIXES:
        return "'" + val
    return val


def sanitize_backfill_text(val: Any) -> str | None:
    if val is None:
        return None
    s = str(val)
    if not s.strip():
        return None
    if s[0] not in ("\t", "\r"):
        s = s.strip()
    return str(sanitize_excel_cell(s))


def parse_finite_float(val: Any) -> float | None:
    if isinstance(val, bool):
        return None
    if isinstance(val, (int, float)):
        f = float(val)
        return f if math.isfinite(f) else None
    if isinstance(val, str):
        cleaned = val.replace(",", "").strip()
        if not cleaned:
            return None
        try:
            f = float(cleaned)
        except ValueError:
            return None
        return f if math.isfinite(f) else None
    return None


def norm_key(val: Any) -> str:
    if val is None:
        return ""
    return str(val).strip()


def cell_matches_key(cell_val: str, target: str) -> bool:
    if cell_val == target:
        return True
    sanitized = str(sanitize_excel_cell(target)).strip()
    return cell_val == sanitized


def has_lock_file(xlsx_path: Path) -> bool:
    parent = xlsx_path.parent
    name = xlsx_path.name
    if not parent.exists():
        return False
    excel_lock = parent / f"~${name}"
    wps_lock = parent / f".~{name}"
    return excel_lock.exists() or wps_lock.exists()


def copy_cell_style(src: Any, dst: Any) -> None:
    if src is None:
        return
    if src.has_style:
        dst.font = copy.copy(src.font)
        dst.fill = copy.copy(src.fill)
        dst.border = copy.copy(src.border)
        dst.alignment = copy.copy(src.alignment)
        dst.number_format = src.number_format


def get_record_value(rec: dict[str, Any], col_name: str) -> Any:
    for key in FIELD_ALIASES.get(col_name, (col_name,)):
        if key in rec and rec[key] is not None:
            return rec[key]
    return None


def last_nonempty_row(ws: Any) -> int:
    for r in range(ws.max_row, 0, -1):
        if any(ws.cell(r, c).value is not None for c in range(1, ws.max_column + 1)):
            return r
    return 0


def ensure_headers(ws: Any, required_cols: list[str]) -> dict[str, int]:
    header_map: dict[str, int] = {}
    max_col = ws.max_column or 0
    for c in range(1, max_col + 1):
        val = ws.cell(1, c).value
        if isinstance(val, str) and val.strip():
            header_map[val.strip()] = c

    template_header = ws.cell(1, max_col) if max_col >= 1 else None
    next_col = max_col + 1
    for col_name in required_cols:
        if col_name not in header_map:
            cell = ws.cell(1, next_col, col_name)
            if template_header is not None and template_header.has_style:
                copy_cell_style(template_header, cell)
            else:
                cell.font = Font(bold=True)
                cell.alignment = Alignment(horizontal="center", vertical="center")
            col_letter = openpyxl.utils.get_column_letter(next_col)
            if not ws.column_dimensions[col_letter].width:
                ws.column_dimensions[col_letter].width = 16
            header_map[col_name] = next_col
            next_col += 1
    return header_map


def create_new_workbook(xlsx_path: Path) -> openpyxl.Workbook:
    wb = openpyxl.Workbook()
    ws = wb.active
    ws.title = "发票清单"
    all_cols = BASE_COLUMNS + EXTENDED_COLUMNS
    thin = Side(style="thin", color="D9D9D9")
    border = Border(left=thin, right=thin, top=thin, bottom=thin)
    header_fill = PatternFill(start_color="F2F4F7", end_color="F2F4F7", fill_type="solid")
    header_font = Font(bold=True)
    for idx, name in enumerate(all_cols, start=1):
        cell = ws.cell(1, idx, name)
        cell.font = header_font
        cell.fill = header_fill
        cell.border = border
        col_letter = openpyxl.utils.get_column_letter(idx)
        ws.column_dimensions[col_letter].width = 18 if idx > 1 else 8
    ws.freeze_panes = "A2"
    return wb


def save_atomic(wb: openpyxl.Workbook, xlsx_path: Path) -> None:
    xlsx_path.parent.mkdir(parents=True, exist_ok=True)
    tmp_path = xlsx_path.parent / f".{xlsx_path.stem}.tmp.{os.getpid()}{xlsx_path.suffix}"
    try:
        wb.save(tmp_path)
        with open(tmp_path, "r+b") as fh:
            os.fsync(fh.fileno())
        os.replace(tmp_path, xlsx_path)
        try:
            dir_fd = os.open(str(xlsx_path.parent), os.O_RDONLY)
            try:
                os.fsync(dir_fd)
            finally:
                os.close(dir_fd)
        except OSError:
            pass
    finally:
        if tmp_path.exists():
            try:
                tmp_path.unlink()
            except OSError:
                pass


def mode_append(xlsx_path: Path, payload: Any) -> int:
    records = payload.get("records", []) if isinstance(payload, dict) else payload
    if not isinstance(records, list):
        raise ValueError("append payload must be a list or {\"records\": [...]}")
    if not records:
        return 0

    if xlsx_path.exists():
        wb = openpyxl.load_workbook(xlsx_path)
        ws = wb["发票清单"] if "发票清单" in wb.sheetnames else wb.active
    else:
        wb = create_new_workbook(xlsx_path)
        ws = wb.active

    # Always ensure A1:M1 + N..U headers exist cleanly while preserving existing columns.
    needed = list(BASE_COLUMNS) + list(EXTENDED_COLUMNS)
    header_map = ensure_headers(ws, needed)

    last_row = last_nonempty_row(ws)
    if last_row < 1:
        last_row = 1

    # Build idempotency lookup sets from existing rows so retries never duplicate rows.
    col_code = header_map["发票代码"]
    col_num = header_map["发票号码"]
    col_doc_kind = header_map["凭证类型"]
    col_msg = header_map["原消息ID"]
    col_file = header_map["文件名"]

    seen_invoices: set[tuple[str, str]] = set()
    seen_no_inv: set[tuple[str, str]] = set()
    seen_etc_trans: set[tuple[str, str]] = set()
    for r in range(2, last_row + 1):
        r_code = norm_key(ws.cell(r, col_code).value)
        r_num = norm_key(ws.cell(r, col_num).value)
        r_kind = norm_key(ws.cell(r, col_doc_kind).value)
        r_msg = norm_key(ws.cell(r, col_msg).value)
        r_file = norm_key(ws.cell(r, col_file).value)
        if r_kind == "etc_trans":
            if r_msg or r_file:
                seen_etc_trans.add((r_msg, r_file))
        elif r_num:
            seen_invoices.add((r_code, r_num))
        elif r_msg or r_file:
            seen_no_inv.add((r_msg, r_file))

    # Infer next sequence number from existing column A if numeric.
    next_seq = 1
    seq_col = header_map.get("序号", 1)
    if last_row >= 2:
        last_seq_val = ws.cell(last_row, seq_col).value
        if isinstance(last_seq_val, (int, float)):
            next_seq = int(last_seq_val) + 1
        else:
            next_seq = last_row

    template_row = last_row if last_row >= 2 else None
    written = 0
    for rec in records:
        if not isinstance(rec, dict):
            continue

        rec_code = norm_key(sanitize_excel_cell(get_record_value(rec, "发票代码")))
        rec_num = norm_key(sanitize_excel_cell(get_record_value(rec, "发票号码")))
        rec_kind = norm_key(sanitize_excel_cell(get_record_value(rec, "凭证类型")))
        rec_msg = norm_key(sanitize_excel_cell(get_record_value(rec, "原消息ID")))
        rec_file = norm_key(sanitize_excel_cell(get_record_value(rec, "文件名")))

        if rec_kind == "etc_trans":
            if (rec_msg or rec_file) and (rec_msg, rec_file) in seen_etc_trans:
                continue
        elif rec_num:
            if (rec_code, rec_num) in seen_invoices:
                continue
        elif rec_msg or rec_file:
            if (rec_msg, rec_file) in seen_no_inv:
                continue

        target_row = last_row + 1
        last_row = target_row

        for col_name, col_idx in header_map.items():
            dst_cell = ws.cell(target_row, col_idx)
            if template_row is not None:
                copy_cell_style(ws.cell(template_row, col_idx), dst_cell)

            if col_name == "序号":
                explicit_seq = get_record_value(rec, "序号")
                if explicit_seq is not None:
                    if isinstance(explicit_seq, (int, float)) and not isinstance(explicit_seq, bool):
                        dst_cell.value = explicit_seq
                        next_seq = int(explicit_seq) + 1
                    else:
                        dst_cell.value = sanitize_excel_cell(explicit_seq)
                else:
                    dst_cell.value = next_seq
                    next_seq += 1
                continue

            val = get_record_value(rec, col_name)
            if val is not None:
                if col_name == "金额":
                    parsed_num = parse_finite_float(val)
                    if parsed_num is not None:
                        dst_cell.value = parsed_num
                    else:
                        dst_cell.value = sanitize_excel_cell(val)
                else:
                    dst_cell.value = sanitize_excel_cell(val)

        if rec_kind == "etc_trans":
            if rec_msg or rec_file:
                seen_etc_trans.add((rec_msg, rec_file))
        elif rec_num:
            seen_invoices.add((rec_code, rec_num))
        elif rec_msg or rec_file:
            seen_no_inv.add((rec_msg, rec_file))

        written += 1

    if written > 0:
        save_atomic(wb, xlsx_path)
    return written


def mode_backfill(xlsx_path: Path, payload: Any) -> int:
    updates = payload.get("updates", []) if isinstance(payload, dict) else payload
    if not isinstance(updates, list):
        raise ValueError("backfill payload must be a list or {\"updates\": [...]}")
    if not updates or not xlsx_path.exists():
        return 0

    wb = openpyxl.load_workbook(xlsx_path)
    ws = wb["发票清单"] if "发票清单" in wb.sheetnames else wb.active
    header_map = ensure_headers(ws, ["发票代码", "发票号码", "报销状态", "飞书审批单号", "原消息ID"])

    col_msg = header_map["原消息ID"]
    col_code = header_map["发票代码"]
    col_num = header_map["发票号码"]
    col_status = header_map["报销状态"]
    col_approval = header_map["飞书审批单号"]
    col_file = header_map.get("文件名")
    col_doc_kind = header_map.get("凭证类型")

    max_row = last_nonempty_row(ws)
    updated_rows = 0

    for upd in updates:
        if not isinstance(upd, dict):
            continue
        target_msg = norm_key(get_record_value(upd, "原消息ID"))
        target_num = norm_key(get_record_value(upd, "发票号码"))
        target_code = norm_key(get_record_value(upd, "发票代码"))
        target_file = norm_key(get_record_value(upd, "文件名"))
        target_kind = norm_key(get_record_value(upd, "凭证类型"))
        new_status = sanitize_backfill_text(get_record_value(upd, "报销状态"))
        new_approval = sanitize_backfill_text(get_record_value(upd, "飞书审批单号"))

        if not target_msg and not target_num and not target_file:
            continue

        for r in range(2, max_row + 1):
            row_msg = norm_key(ws.cell(r, col_msg).value)
            row_num = norm_key(ws.cell(r, col_num).value)
            row_code = norm_key(ws.cell(r, col_code).value)
            row_file = norm_key(ws.cell(r, col_file).value) if col_file else ""
            row_kind = norm_key(ws.cell(r, col_doc_kind).value) if col_doc_kind else ""

            if row_kind == "etc_trans" and target_kind != "etc_trans":
                continue

            if target_num:
                # Never fall through to source_msg_id when target_num is non-empty!
                matched = (
                    bool(row_num)
                    and cell_matches_key(row_num, target_num)
                    and (
                        not target_code
                        or not row_code
                        or cell_matches_key(row_code, target_code)
                    )
                )
            elif target_msg:
                # Match empty-invoice-number rows by source_msg_id (and filename if supplied).
                matched = (
                    row_num == ""
                    and cell_matches_key(row_msg, target_msg)
                    and (not target_file or cell_matches_key(row_file, target_file))
                )
            else:
                # Match empty-invoice-number, empty-source_msg_id rows strictly by filename.
                matched = (
                    row_num == ""
                    and row_msg == ""
                    and bool(target_file)
                    and bool(col_file)
                    and cell_matches_key(row_file, target_file)
                )

            if matched:
                if new_status is not None:
                    ws.cell(r, col_status).value = new_status
                if new_approval is not None:
                    ws.cell(r, col_approval).value = new_approval
                updated_rows += 1

    if updated_rows > 0:
        save_atomic(wb, xlsx_path)
    return updated_rows


def main() -> int:
    parser = argparse.ArgumentParser(description="Append/backfill invoice ledger safely")
    parser.add_argument("--xlsx", required=True, help="Target xlsx path")
    parser.add_argument("--mode", required=True, choices=["append", "backfill"])
    parser.add_argument("--input", required=False, help="Optional JSON file path instead of stdin")
    args = parser.parse_args()

    xlsx_path = Path(args.xlsx)
    if has_lock_file(xlsx_path):
        print(json.dumps({"ok": True, "written_rows": 0, "deferred_locked": True}))
        return 0

    if args.input:
        raw_text = Path(args.input).read_text(encoding="utf-8")
    else:
        raw_text = sys.stdin.read()

    raw_text = raw_text.strip()
    payload: Any = json.loads(raw_text) if raw_text else {}

    if args.mode == "append":
        written = mode_append(xlsx_path, payload)
    else:
        written = mode_backfill(xlsx_path, payload)

    print(json.dumps({"ok": True, "written_rows": written, "deferred_locked": False}))
    return 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except Exception as exc:
        print(json.dumps({"ok": False, "written_rows": 0, "deferred_locked": False, "error": str(exc)}))
        sys.exit(1)
