//! 同一段真实显示时间内，流畅与清晰必须同时成立。只用合成数据，不依赖显示设备。
//! @author kongweiguang

use super::*;

/// 给每个可见帧同样的笔画分数，先单独验证文字质量不能被高帧率抵消。
fn segment(fps: u64, f1: f64) -> Vec<Update> {
    (0..6 * fps)
        .map(|i| Update {
            at_us: i * 1_000_000 / fps,
            source_us: i * 1_000_000 / fps,
            quality: Some(TextScore {
                f1,
                weakest_line_f1: f1,
                contrast: 180.0,
                confused: 0,
            }),
        })
        .collect()
}

/// 60 帧也不能放过模糊的滚动文字。
#[test]
fn sharp_text_and_motion_are_both_required() {
    let check = |f1| assess_motion(&segment(60, f1), 0, Profile::Fast);
    assert!(check(98.0).passed());
    let blurred = check(55.0);
    assert!(!blurred.passed());
    assert!(blurred.fluent);
    assert!(!blurred.legible);
}

/// 即便平均实收超过 50 帧，短暂停住后补画仍然会打断用户的操作。
#[test]
fn freezes_inside_and_at_both_edges_block_a_sharp_stream() {
    for start in [0, 2_000_000, 5_850_000] {
        let mut run = segment(60, 95.0);
        run.retain(|u| !(start..start + 150_000).contains(&u.at_us));
        let result = assess_motion(&run, 0, Profile::Fast);
        assert!(result.legible);
        assert!(!result.fluent, "漏过了从 {start}us 开始的停顿");
    }
}

/// 均值和最长停顿都合格时，仍要抓住操作中间恰好跨过自然秒的持续低帧。
#[test]
fn one_second_of_low_motion_is_not_hidden_by_the_average() {
    let mut frames = segment(60, 98.0);
    frames.retain(|f| !(1_500_000..2_500_000).contains(&f.at_us));
    frames.extend(segment(15, 98.0).into_iter().take(15).map(|mut frame| {
        frame.at_us += 1_500_000;
        frame.source_us = frame.at_us;
        frame
    }));
    frames.sort_by_key(|u| u.at_us);
    let report = assess_motion(&frames, 0, Profile::Office);
    assert!(report.fps > 45.0 && report.p95_us <= 50_000 && report.longest_us < 100_000);
    assert!(report.slowest_second < 20 && !report.fluent);
}

/// 规律地攒帧再突发显示，平均帧率可以很高。办公和高带宽均要限制长尾抖动。
#[test]
fn high_averages_do_not_excuse_bad_pacing() {
    let mut bursty = segment(60, 95.0);
    for (i, update) in bursty.iter_mut().enumerate() {
        update.at_us = (i / 5) as u64 * 83_333 + (i % 5) as u64 * 4_000;
        update.source_us = update.at_us;
    }
    for profile in [Profile::Office, Profile::Fast] {
        assert!(!assess_motion(&bursty, 0, profile).fluent);
    }
    assert!(assess_motion(&segment(30, 94.0), 0, Profile::Office).passed());
    assert!(assess_motion(&segment(45, 94.0), 0, Profile::Fast).passed());
    assert!(!assess_motion(&segment(30, 94.0), 0, Profile::Fast).passed());
}

/// 不能用少数清楚的取样代表整段运动，也不能遗漏细字对比度不足或字符混淆。
#[test]
fn reject_missing_or_indistinct_samples() {
    let motion = |data: &[Update]| assess_motion(data, 0, Profile::Office);
    let mut stream = segment(30, 92.0);
    for update in &mut stream[60..90] {
        update.quality = None;
    }
    assert!(!motion(&stream).legible);
    let mut stream = segment(30, 95.0);
    stream[60].quality.as_mut().unwrap().confused = 1;
    assert!(!motion(&stream).legible);
    stream[60].quality = Some(TextScore {
        f1: 99.0,
        weakest_line_f1: 99.0,
        contrast: 30.0,
        confused: 0,
    });
    assert!(!motion(&stream).legible);
    assert!(!motion(&[]).passed());
}

/// 静止期间允许只发送最后一张图，停错位置、停下仍糊、过迟才清晰都要被发现。
#[test]
fn idle_is_graded_on_final_text_not_frames_per_second() {
    let sharp = TextScore {
        f1: 96.0,
        weakest_line_f1: 96.0,
        contrast: 154.0,
        confused: 0,
    };
    let held = Update {
        at_us: STOP + 75_000,
        source_us: STOP,
        quality: Some(sharp),
    };
    assert!(assess_idle(&[held]).legible);
    assert!(!assess_idle(&[]).legible);
    assert!(
        !assess_idle(&[Update {
            at_us: STOP - 1,
            ..held
        }])
        .legible
    );
    assert!(
        !assess_idle(&[Update {
            at_us: STOP + 650_000,
            ..held
        }])
        .legible
    );
    let blurred = Update {
        at_us: STOP + 135_000,
        source_us: STOP,
        quality: Some(TextScore { f1: 85.0, ..sharp }),
    };
    assert!(!assess_idle(&[held, blurred]).legible);
    assert!(
        assess_idle(&[
            blurred,
            Update {
                at_us: STOP + 420_000,
                ..held
            }
        ])
        .legible
    );
}

/// 滚屏最后一帧即使足够清楚，若是停下前的旧位置，仍不算静止画面验收成功。
#[test]
fn delayed_pre_stop_frame_cannot_substitute_for_final_text() {
    let stale = Update {
        at_us: STOP + 22_000,
        source_us: STOP - 30_000,
        quality: Some(TextScore {
            f1: 98.0,
            weakest_line_f1: 98.0,
            contrast: 180.0,
            confused: 0,
        }),
    };
    assert!(!assess_idle(&[stale]).legible);
}

/// 字形必须与对应采集瞬间的同位置原文比较。跨越图像顶边的字也要完整纳入。
#[test]
fn scroll_alignment_and_lookalike_glyphs() {
    let mut crop = chart::reference().to_vec();
    for offset in [0, 33, 181, 207, 223] {
        crop.copy_from_slice(chart::reference());
        crop.rotate_left(offset * chart::WIDTH);
        let score = chart::score(&crop, offset);
        assert_eq!(score.f1, 100.0);
        assert_eq!(score.confused, 0);
        assert!(score.contrast > 100.0);
    }
    crop.copy_from_slice(chart::reference());
    // 只把最末行的 0 换成 O。整张图几乎没变，仍应被单字检查拦下。
    for row in crop
        .as_chunks_mut::<{ chart::WIDTH }>()
        .0
        .iter_mut()
        .skip(196)
    {
        row.copy_within(36..46, 16);
    }
    let score = chart::score(&crop, 0);
    assert!(score.f1 > 99.0);
    assert_eq!(score.confused, 1);
    assert!(chart::score(&crop, 9).f1 < 80.0);
    assert_eq!(chart::score(&vec![235; crop.len()], 0).f1, 0.0);
}

/// 解码端复画同一张旧图，不能凭借不断变化的显示时间把停顿伪装成 60 帧。
#[test]
fn repeated_or_delayed_content_cannot_count_as_fresh_frames() {
    let mut held = segment(60, 92.0);
    for item in &mut held[120..135] {
        item.source_us = 2_000_000;
    }
    assert!(!assess_motion(&held, 0, Profile::Fast).fluent);
    let mut delayed = segment(60, 92.0);
    for item in &mut delayed {
        item.at_us += SECOND;
    }
    assert!(!assess_motion(&delayed, SECOND, Profile::Fast).fluent);
}

/// 三段必须来自同一轮。恢复时不能用后来流畅的部分覆盖开头的停顿。
#[test]
fn require_two_good_motion_windows_and_prompt_resume() {
    let mut all = Vec::new();
    all.extend(segment(60, 96.0).into_iter().map(|u| Update {
        at_us: STOP - MOTION + u.at_us,
        source_us: STOP - MOTION + u.source_us,
        ..u
    }));
    all.push(Update {
        source_us: STOP,
        at_us: STOP + 70_000,
        quality: all[0].quality,
    });
    all.extend(segment(60, 96.0).into_iter().map(|u| Update {
        at_us: RESUME + 250_000 + u.at_us,
        source_us: RESUME + 250_000 + u.source_us,
        ..u
    }));
    let res = assess(&all, Profile::Fast);
    assert!(res.moving.passed() && res.resting.legible && res.resumed.passed());
    assert!(!res.passed);
    for u in &mut all[361..] {
        u.at_us -= 180_000;
        u.source_us -= 180_000;
    }
    assert!(assess(&all, Profile::Fast).passed);
    all[530].quality.as_mut().unwrap().f1 = 61.0;
    assert!(!assess(&all, Profile::Fast).passed);
}

/// 采样文件与时间线必须一一配对，实际路径与声明不符或报告提前结束都不能得到通过。
#[test]
fn reject_wrong_routes_partial_traces_and_truncated_pixels() {
    let seen = Seen {
        at_us: 5 * SECOND,
        source_us: 5 * SECOND - 8_000,
        direct: true,
        sampled: true,
    };
    let source = [seen.source_us];
    let mut recording = Recording {
        frames: vec![seen],
        pixels: chart::reference().to_vec(),
    };
    assert!(recording.align(0, &source, true).is_ok());
    assert!(recording.align(0, &source, false).is_err());
    assert!(recording.align(0, &[], true).is_err());
    recording.pixels.pop();
    assert!(recording.align(0, &source, true).is_err());
    recording.pixels.push(0);
    recording.pixels.push(0);
    assert!(recording.align(0, &source, true).is_err());
    assert!(!assess(&[], Profile::Fast).passed);
}

/// 静帧细化会刷新时间戳，须比对已提交的停读画面，不能因此接受运动期的未知时间戳。
#[test]
fn refinement_uses_the_last_idle_capture_only() {
    let captured = STOP + 12_000;
    let refined = captured + 70_000;
    let mut recording = Recording {
        frames: vec![Seen {
            at_us: refined + 10_000,
            source_us: refined,
            direct: false,
            sampled: true,
        }],
        pixels: chart::reference().to_vec(),
    };
    let sources = [0, STOP - 10_000, captured, RESUME + 5_000];
    let aligned = recording.align(0, &sources, false).unwrap();
    assert_eq!(aligned[0].source_us, captured);
    assert!(assess_idle(&aligned).legible);
    assert!(recording.align(0, &sources[..2], false).is_err());
    recording.frames[0].source_us = captured - 1;
    assert!(recording.align(0, &sources, false).is_err());
    recording.frames[0].source_us = RESUME + 1;
    recording.frames[0].at_us = RESUME + 10_000;
    assert!(recording.align(0, &sources, false).is_err());
}

/// 一旦清晰静帧被旧画面覆盖，必须重新等到停读位置清晰。
#[test]
fn delayed_content_cannot_replace_settled_text() {
    let mut held = segment(30, 96.0)[0];
    held.at_us = STOP + 60_000;
    held.source_us = STOP;
    let mut stale = held;
    stale.at_us = STOP + 320_000;
    stale.source_us = STOP - 125_000;
    assert!(!assess_idle(&[held, stale]).legible);
}

/// 只擦掉一行没有易混字的中文。其他行完全清晰时，整图笔画分仍然可能高于滚动阈值。
#[test]
fn one_unreadable_line_is_enough_to_fail() {
    let mut crop = chart::reference().to_vec();
    crop[..28 * chart::WIDTH].fill(249);
    let score = chart::score(&crop, 0);
    assert!(score.f1 >= 80.0 && score.confused == 0 && score.contrast > 100.0);
    assert!(!score.clear(80.0));
}

/// 当一段运动里的所有文字抽样恰好都是回退重画的旧帧，不能拿这些图替新出现的内容作证。
#[test]
fn stale_crops_cannot_certify_unmeasured_motion() {
    let mut frames = segment(60, 97.0);
    for (i, u) in frames.iter_mut().enumerate() {
        if i % 8 == 1 {
            u.source_us = 0;
        } else {
            u.quality = None;
        }
    }
    let motion = assess_motion(&frames, 0, Profile::Fast);
    assert!(motion.fluent);
    assert!(!motion.legible);
}

/// 没有任何取样或静止时被标成无取样，无法验收。不能凭其他阶段推断静帧清楚。
#[test]
fn cannot_accept_missing_idle_evidence() {
    assert!(Recording::default().align(0, &[0], false).is_err());
    let trace = Recording {
        frames: vec![
            Seen {
                at_us: STOP - 5,
                source_us: STOP - 7,
                direct: false,
                sampled: true,
            },
            Seen {
                at_us: STOP + 25,
                source_us: STOP + 15,
                direct: false,
                sampled: false,
            },
        ],
        pixels: chart::reference().to_vec(),
    };
    assert!(trace.align(0, &[STOP - 7, STOP + 15], false).is_err());
}

/// 两个合法的采集时间也可能组成无效时间线，不能使用倒序或早于采集的呈现记录。
#[test]
fn reject_impossible_clocks() {
    let mut trace = Recording {
        frames: vec![
            Seen {
                at_us: 8,
                source_us: 5,
                direct: true,
                sampled: true,
            },
            Seen {
                at_us: 7,
                source_us: 6,
                direct: true,
                sampled: true,
            },
        ],
        pixels: chart::reference().repeat(2),
    };
    assert!(trace.align(0, &[5, 6], true).is_err());
    trace.frames[1].at_us = 9;
    trace.frames[1].source_us = 10;
    assert!(trace.align(0, &[5, 10], true).is_err());
    trace.frames[1].at_us = 12;
    assert!(trace.align(0, &[5, 10, 5], true).is_err());
}
