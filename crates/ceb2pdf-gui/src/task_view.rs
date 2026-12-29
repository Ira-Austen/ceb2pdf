use std::path::Path;
use std::rc::Rc;

use ceb2pdf_core::stamp::SealStamp;
use ceb2pdf_core::toc::TocNode;
use ceb2pdf_core::{DocumentFormat, ProtectionKind, is_ceb_path};
use slint::{Image, Model, ModelRc, Rgba8Pixel, SharedPixelBuffer, SharedString, VecModel};

use crate::app_state::{AppState, TaskRecord, format_size};
use crate::{AppWindow, TaskItem, TocPreviewItem};

pub fn sync_ui(ui: &AppWindow, st: &mut AppState) {
    let total = st.tasks.len() as i32;
    let running = st.tasks.iter().filter(|t| t.status == 1).count() as i32;
    let done = st.tasks.iter().filter(|t| t.status == 2).count() as i32;
    let pending = st.tasks.iter().filter(|t| t.status == 0).count() as i32;
    let failed = st.tasks.iter().filter(|t| t.status == 3).count() as i32;

    let has_password_tasks = st.tasks.iter().any(|t| {
        (t.status == 0 || t.status == 3)
            && t.info.as_ref().is_some_and(|i| i.is_password_protected())
    });

    ui.set_count_all(total);
    ui.set_count_running(running);
    ui.set_count_done(done);
    ui.set_count_pending(pending);
    ui.set_count_failed(failed);
    ui.set_selected_task_id(st.selected_id);
    ui.set_has_password_tasks(has_password_tasks);

    let total_bytes: u64 = st.tasks.iter().map(|t| t.file_size).sum();
    let summary = if total == 0 {
        "请拖放或添加 .ceb / .cebx 文件开始转换".to_string()
    } else if running > 0 {
        format!(
            "正在转换 {}/{} 个文件 · 总大小 {}",
            done + running,
            total,
            format_size(total_bytes)
        )
    } else if done > 0 && done == total {
        let warn_count = st
            .tasks
            .iter()
            .filter(|t| t.status == 2 && !t.warning_text.is_empty())
            .count();
        if warn_count > 0 {
            format!(
                "全部 {} 个文件转换完成（{} 个无文本层，建议优先转 PDF） · 总大小 {}",
                done,
                warn_count,
                format_size(total_bytes)
            )
        } else {
            format!(
                "全部 {} 个文件转换完成 · 总大小 {}",
                done,
                format_size(total_bytes)
            )
        }
    } else if failed > 0 && done + failed == total {
        if done > 0 {
            format!(
                "转换结束：成功 {} 个，失败 {} 个 · 总大小 {}",
                done,
                failed,
                format_size(total_bytes)
            )
        } else {
            format!(
                "转换失败：{} 个文件均未成功 · 总大小 {}",
                failed,
                format_size(total_bytes)
            )
        }
    } else if failed > 0 && pending > 0 {
        format!(
            "已选 {} 个文件（成功 {}，失败 {}，待转换 {}） · 总大小 {}",
            total,
            done,
            failed,
            pending,
            format_size(total_bytes)
        )
    } else {
        format!(
            "已选 {} 个文件 · 总大小 {}",
            total,
            format_size(total_bytes)
        )
    };
    ui.set_bottom_summary(summary.into());

    // Reuse persistent VecModel<TaskItem> in place so progress updates don't churn Slint list delegates.
    let visible: Vec<TaskItem> = st
        .tasks
        .iter()
        .filter(|t| match st.active_filter {
            1 => t.status == 1,
            2 => t.status == 2,
            3 => t.status == 0,
            4 => t.status == 3,
            _ => true,
        })
        .map(record_to_ui_item)
        .collect();
    let existing = ui.get_visible_tasks();
    if let Some(model) = existing.as_any().downcast_ref::<VecModel<TaskItem>>() {
        let old_len = model.row_count();
        let new_len = visible.len();
        let common = old_len.min(new_len);
        for (i, item) in visible.into_iter().enumerate() {
            if i < common {
                model.set_row_data(i, item);
            } else {
                model.push(item);
            }
        }
        while model.row_count() > new_len {
            model.remove(model.row_count() - 1);
        }
    } else {
        ui.set_visible_tasks(ModelRc::from(Rc::new(VecModel::from(visible))));
    }

    // Update Document Passport & Seal Preview (Tab 1)
    if let Some(sel) = st.tasks.iter().find(|t| t.id == st.selected_id) {
        ui.set_detail_has_selection(true);
        ui.set_detail_file_name(sel.file_name.clone().into());
        ui.set_detail_file_path(sel.path.display().to_string().into());
        if let Some(ref info) = sel.info {
            let ver_text = match info.format {
                DocumentFormat::Ceb => {
                    format!("CEB {}.{:02}", info.version_major, info.version_minor)
                }
                DocumentFormat::Cebx => match info.cebx_subset.as_deref() {
                    Some(s) => {
                        format!("CEBX {}.{} ({})", info.version_major, info.version_minor, s)
                    }
                    None => format!("CEBX {}.{}", info.version_major, info.version_minor),
                },
            };
            ui.set_detail_ceb_version(ver_text.into());
            let cipher_label = match info.format {
                DocumentFormat::Cebx => "XDA / XML 原生版式".to_string(),
                DocumentFormat::Ceb => info
                    .stream_algorithm
                    .map(|a| a.name().to_string())
                    .unwrap_or_else(|| "无流加密".to_string()),
            };
            ui.set_detail_cipher(cipher_label.into());
            let protection_label = match info.protection_kind() {
                ProtectionKind::Drm => "DRM 加密（不支持）",
                ProtectionKind::CebxLocalSecurity => "口令保护 (CEBX LocalSecurity)",
                ProtectionKind::CebSecurity => "口令保护 (SECURITY_CEB)",
                ProtectionKind::PdfStandard => "口令保护 (Standard)",
                ProtectionKind::None => match info.format {
                    DocumentFormat::Cebx => "非 DRM 公开 CEBX",
                    DocumentFormat::Ceb => "非 DRM 公开文档",
                },
            };
            ui.set_detail_protection(protection_label.into());
            if let Some(ref pdf) = info.pdf {
                ui.set_detail_pages(pdf.page_count as i32);
                ui.set_detail_streams(pdf.stream_count as i32);
                ui.set_detail_fonts(pdf.fonts.join(" · ").into());
            } else {
                ui.set_detail_pages(0);
                ui.set_detail_streams(0);
                ui.set_detail_fonts(SharedString::default());
            }

            let cache_key = (sel.id, sel.info_rev);
            if st.cached_stamp_key != Some(cache_key) {
                st.cached_stamp_key = Some(cache_key);
                if let Some(stamp) = info.stamps.first() {
                    ui.set_detail_has_stamp(true);
                    ui.set_detail_stamp_image(stamp_to_slint_image(stamp));
                    let count_suffix = if info.stamps.len() > 1 {
                        format!("（共 {} 枚）", info.stamps.len())
                    } else {
                        String::new()
                    };
                    let w_pt = (stamp.rect.right - stamp.rect.left).max(0.0);
                    let h_pt = (stamp.rect.bottom - stamp.rect.top).max(0.0);
                    ui.set_detail_stamp_meta(
                        format!(
                            "签章人：{}{} · 第 {} 页 · 位图 {}×{} · 物理尺寸 {:.0}×{:.0} pt · 坐标 ({:.0}, {:.0})–({:.0}, {:.0})",
                            stamp.signer.as_deref().unwrap_or("未标注"),
                            count_suffix,
                            stamp.page,
                            stamp.width,
                            stamp.height,
                            w_pt,
                            h_pt,
                            stamp.rect.left,
                            stamp.rect.top,
                            stamp.rect.right,
                            stamp.rect.bottom
                        )
                        .into(),
                    );
                } else {
                    ui.set_detail_has_stamp(false);
                    ui.set_detail_stamp_meta(SharedString::default());
                }
            }

            if st.cached_toc_key != Some(cache_key) {
                st.cached_toc_key = Some(cache_key);
                let mut toc_flat = Vec::new();
                flatten_toc_preview(&info.toc_tree, 0, &mut toc_flat);
                ui.set_detail_toc_items(ModelRc::from(Rc::new(VecModel::from(toc_flat))));
            }
        } else {
            ui.set_detail_ceb_version("解析中...".into());
            ui.set_detail_cipher("-".into());
            ui.set_detail_protection("-".into());
            ui.set_detail_pages(0);
            ui.set_detail_streams(0);
            ui.set_detail_fonts(SharedString::default());
            if st.cached_stamp_key.is_some() {
                st.cached_stamp_key = None;
                ui.set_detail_has_stamp(false);
                ui.set_detail_stamp_meta(SharedString::default());
            }
            if st.cached_toc_key.is_some() {
                st.cached_toc_key = None;
                ui.set_detail_toc_items(ModelRc::default());
            }
        }

        let outs: Vec<String> = sel
            .written_files
            .iter()
            .map(|p| p.display().to_string())
            .collect();
        ui.set_detail_error_text(if sel.status == 3 {
            sel.status_detail.clone().into()
        } else {
            SharedString::default()
        });
        ui.set_detail_warning_text(sel.warning_text.clone().into());
        ui.set_detail_outputs_text(outs.join("\n").into());
    } else {
        st.cached_stamp_key = None;
        st.cached_toc_key = None;
        ui.set_detail_has_selection(false);
        ui.set_detail_has_stamp(false);
        ui.set_detail_error_text(SharedString::default());
        ui.set_detail_warning_text(SharedString::default());
        ui.set_detail_outputs_text(SharedString::default());
        ui.set_detail_toc_items(ModelRc::default());
    }
}

fn record_to_ui_item(t: &TaskRecord) -> TaskItem {
    let (pages, ver, cipher, is_drm, is_password_protected, stamp_cnt, signer, toc_cnt) =
        match &t.info {
            Some(info) => (
                info.pdf.as_ref().map(|p| p.page_count as i32).unwrap_or(0),
                match info.format {
                    DocumentFormat::Ceb => {
                        format!("CEB {}.{:02}", info.version_major, info.version_minor)
                    }
                    DocumentFormat::Cebx => {
                        format!("CEBX {}.{}", info.version_major, info.version_minor)
                    }
                },
                match info.format {
                    DocumentFormat::Cebx => "XML/XDA".to_string(),
                    DocumentFormat::Ceb => info
                        .stream_algorithm
                        .map(|a| a.name().to_string())
                        .unwrap_or_default(),
                },
                info.protection_kind() == ProtectionKind::Drm,
                info.is_password_protected(),
                info.stamps.len() as i32,
                info.stamps
                    .first()
                    .and_then(|s| s.signer.clone())
                    .unwrap_or_default(),
                info.toc_entries.len() as i32,
            ),
            None => (
                0,
                String::new(),
                String::new(),
                false,
                false,
                0,
                String::new(),
                0,
            ),
        };

    let primary_out = t
        .written_files
        .first()
        .map(|p| p.display().to_string())
        .unwrap_or_default();
    let short_label = |p: &Path| match p.extension().and_then(|e| e.to_str()) {
        Some("docx") => "Word",
        Some("pdf") => "PDF",
        Some("md") => "MD",
        _ => "打开",
    };
    let has_second_output = t.written_files.len() >= 2;
    let (open_label, second_open_label) = if has_second_output {
        (
            short_label(&t.written_files[0]),
            short_label(&t.written_files[1]),
        )
    } else {
        let lbl = match t
            .written_files
            .first()
            .and_then(|p| p.extension())
            .and_then(|e| e.to_str())
        {
            Some("docx") => "打开 Word",
            Some("pdf") => "打开 PDF",
            Some("md") => "打开 MD",
            _ => "打开文件",
        };
        (lbl, "")
    };

    let input_badge = match &t.info {
        Some(info) if info.format == DocumentFormat::Cebx => "CEBX",
        _ if is_ceb_path(&t.path)
            && t.path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("cebx")) =>
        {
            "CEBX"
        }
        _ => "CEB",
    };

    TaskItem {
        id: t.id,
        file_name: t.file_name.clone().into(),
        file_path: t.path.display().to_string().into(),
        size_text: format_size(t.file_size).into(),
        page_count: pages,
        ceb_version: ver.into(),
        cipher_name: cipher.into(),
        is_drm,
        is_password_protected,
        stamp_count: stamp_cnt,
        stamp_signer: signer.into(),
        toc_count: toc_cnt,
        status: t.status,
        progress: t.progress,
        status_detail: t.status_detail.clone().into(),
        has_warning: !t.warning_text.is_empty(),
        warning_text: t.warning_text.clone().into(),
        elapsed_text: t.elapsed_text.clone().into(),
        input_badge: input_badge.into(),
        output_badge: t.output_badge.clone().into(),
        primary_output_path: primary_out.into(),
        open_button_label: open_label.into(),
        has_second_output,
        second_open_button_label: second_open_label.into(),
    }
}

fn stamp_to_slint_image(stamp: &SealStamp) -> Image {
    let mut buf = SharedPixelBuffer::<Rgba8Pixel>::new(stamp.width, stamp.height);
    let dst = buf.make_mut_bytes();
    let n = dst.len().min(stamp.rgba.len());
    dst[..n].copy_from_slice(&stamp.rgba[..n]);
    Image::from_rgba8(buf)
}

fn flatten_toc_preview(nodes: &[TocNode], depth: i32, out: &mut Vec<TocPreviewItem>) {
    for node in nodes {
        out.push(TocPreviewItem {
            indent: depth.min(4),
            title: node.entry.title.clone().into(),
            page: node.entry.page as i32,
        });
        flatten_toc_preview(&node.children, depth + 1, out);
    }
}
