//! 0x15 档位表解析
//!
//! 档位头（相对数据段）：
//! ```text
//! data[0] = fixlen << 4 | ppslen
//! data[1] = sprCnt << 4 | sprIdx      ← 低半字节不可信（固件曾填错）
//! data[2] = eprFixCnt << 4 | avslen
//! data[3..]:
//!     Fix    3B  [volt(V, 1B)] [curr mA, u16 LE]
//!     PPS    5B  [vmin(0.1V)] [vmax mV, u16 LE] [cur mA, u16 LE]
//!     SPRAVS 4B  [seg1 curr, u16 LE] [seg2 curr, u16 LE]  ← 单位 10mA
//!     EPR    3B  同 Fix
//!     AVS    4B  [vmin(V)] [vmax mV, u16 LE] [PDP W, 1B]
//! ```
//!
//! ★ 核心设计：**不信任档位头**。用「字节总数必须刚好用尽」的硬约束反解
//!   `(nPps, nSpr)` —— 因 4k mod 5（k=0..3）余数互不相同，解唯一。
//!   档位头只用来在日志里报告「它原来写错了什么」。
//!
//! 背景：固件曾把 SPRAVS 计入 `ppslen`、或把 `sprCnt` 填 0，
//! 导致 4 字节被当 5 字节 PPS 读，界面凭空多出一个「看起来合理」的 PPS 档。

/// 小端 u16（0x15 数据段里的整数都是小端）
#[inline]
pub fn u16_le(a: &[u8], i: usize) -> u16 {
    (a.get(i).copied().unwrap_or(0) as u16) | ((a.get(i + 1).copied().unwrap_or(0) as u16) << 8)
}

/// 档位头三字节
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Head {
    pub fixlen: u32,
    pub ppslen: u32,
    pub spr_cnt: u32,
    pub spr_idx: u32,
    pub epr_fix: u32,
    pub avs_len: u32,
}

impl Head {
    pub fn parse(data: &[u8]) -> Option<Head> {
        if data.len() < 6 {
            return None;
        }
        let n0 = data[0];
        let n1 = data[1];
        let n2 = data[2];
        if n0 == 0 && n1 == 0 && n2 == 0 {
            return None;
        }
        let epr_len = n2 >> 4;
        let avs_len = (n2 & 0x0F) as u32;
        Some(Head {
            fixlen: (n0 >> 4) as u32,
            ppslen: (n0 & 0x0F) as u32,
            spr_cnt: (n1 >> 4) as u32,
            spr_idx: (n1 & 0x0F) as u32,
            epr_fix: epr_len.saturating_sub(avs_len as u8) as u32,
            avs_len,
        })
    }
}

/// 一档
#[derive(Debug, Clone, PartialEq)]
pub struct TierRow {
    pub tag: String,
    /// 目标电压 mV
    pub v: u32,
    /// 目标电流 mA
    pub i: u32,
    pub vmin: u32,
    pub vmax: u32,
    pub imin: u32,
    pub imax: u32,
    /// 可调档
    pub adj: bool,
    /// 满功率 W
    pub w: f32,
    /// SPRAVS 的两段电流 `[[vlo, vhi, mA], ...]`
    pub segs: Option<Vec<[u32; 3]>>,
    /// VFC 的「11V 档 / 20V 档」电流轨 `[[上限电压 mV, mA], ...]`
    pub rail_i: Option<Vec<[u32; 2]>>,
    /// AVS 的 PDP
    pub pw: Option<u32>,
    /// 仅调压（QC3.0 / QC3+ / SVOOC）
    pub no_i: bool,
    /// AVS：电流恒定
    pub i_flat: bool,
    pub vs: u32,
    pub is: u32,
}

impl TierRow {
    pub(crate) fn base(tag: &str) -> TierRow {
        TierRow {
            tag: tag.to_string(),
            v: 0,
            i: 0,
            vmin: 0,
            vmax: 0,
            imin: 0,
            imax: 0,
            adj: false,
            w: 0.0,
            segs: None,
            rail_i: None,
            pw: None,
            no_i: false,
            i_flat: false,
            vs: 100,
            is: 50,
        }
    }
}

/// PPS 5B 合法性打分；越界返回 None
fn score_pps_seq(a: &[u8], o: usize) -> Option<i32> {
    if o + 5 > a.len() {
        return None;
    }
    let vmin = a[o] as u32 * 100;
    let vmax = u16_le(a, o + 1) as u32;
    let cur = u16_le(a, o + 3) as u32;
    if !(2000..=6000).contains(&vmin) {
        return None;
    }
    if !(3300..=21000).contains(&vmax) {
        return None;
    }
    if vmax <= vmin {
        return None;
    }
    if !(100..=10000).contains(&cur) {
        return None;
    }
    let mut s = 3;
    if vmax % 100 == 0 {
        s += 2;
    }
    if cur % 50 == 0 {
        s += 2;
    }
    if (3000..=3400).contains(&vmin) {
        s += 2;
    }
    Some(s)
}

/// SPRAVS 4B 合法性打分；越界返回 None
fn score_spr_seq(a: &[u8], o: usize) -> Option<i32> {
    if o + 4 > a.len() {
        return None;
    }
    let s0 = u16_le(a, o) as u32;
    let s1 = u16_le(a, o + 2) as u32;
    let ok = |v: u32| (100..=1600).contains(&v);
    if !ok(s0) || !ok(s1) {
        return None;
    }
    let mut s = 3;
    if s0 % 5 == 0 && s1 % 5 == 0 {
        s += 2;
    }
    if s0 >= s1 {
        s += 2;
    }
    Some(s)
}

/// SPR AVS 电流规范化（PD3.2 硬约束）
///
/// - SPR AVS：9–15V 段与 15–20V 段**各自独立**，每段只能是 **3A 或 5A**
/// - EPR AVS：只有**一个**电流字段，**固定 5A**
///
/// 固件按 mA 上报的原始值必须就近收敛，否则界面会给出规范里不存在的电流档。
pub fn spr_cur_norm(ma: u32, is_epr: bool) -> u32 {
    if is_epr {
        return 5000;
    }
    if ma == 0 {
        return 5000;
    }
    if ma <= 4000 {
        3000
    } else {
        5000
    }
}

/// 在 pps+spr 区间里找出 SPRAVS 真正占哪几档（绝对下标）
fn spr_slots(
    a: &[u8],
    fixlen: usize,
    ppslen: usize,
    spr_cnt: usize,
    tail_room: Option<usize>,
) -> Option<Vec<usize>> {
    let region = ppslen + spr_cnt;
    if spr_cnt == 0 || region == 0 {
        return Some(vec![]);
    }
    if spr_cnt >= region {
        return Some((0..region).map(|j| fixlen + j).collect());
    }
    let mut best: Option<Vec<usize>> = None;
    let mut best_sc = i32::MIN;
    let mut best_exact = false;
    let mut pick = vec![0usize; spr_cnt];

    #[allow(clippy::too_many_arguments)]
    fn rec(
        pick: &mut Vec<usize>,
        depth: usize,
        start: usize,
        spr_cnt: usize,
        region: usize,
        a: &[u8],
        fixlen: usize,
        tail_room: Option<usize>,
        best: &mut Option<Vec<usize>>,
        best_sc: &mut i32,
        best_exact: &mut bool,
    ) {
        if depth == spr_cnt {
            let mut o = fixlen * 3;
            let mut sc: i32 = 0;
            for k in 0..region {
                let is_spr = pick.contains(&k);
                let s = if is_spr {
                    score_spr_seq(a, o)
                } else {
                    score_pps_seq(a, o)
                };
                let s = match s {
                    Some(v) => v,
                    None => return,
                };
                sc += s;
                o += if is_spr { 4 } else { 5 };
            }
            let exact = match tail_room {
                Some(need) => o + need == a.len(),
                None => false,
            };
            if o + tail_room.unwrap_or(0) > a.len() {
                return;
            }
            if exact {
                sc += 4;
            }
            if sc > *best_sc || (sc == *best_sc && exact && !*best_exact) {
                *best_sc = sc;
                *best_exact = exact;
                *best = Some(pick.iter().map(|v| fixlen + v).collect());
            }
            return;
        }
        for j in start..=(region - (spr_cnt - depth)) {
            pick[depth] = j;
            rec(
                pick,
                depth + 1,
                j + 1,
                spr_cnt,
                region,
                a,
                fixlen,
                tail_room,
                best,
                best_sc,
                best_exact,
            );
        }
    }

    rec(
        &mut pick,
        0,
        0,
        spr_cnt,
        region,
        a,
        fixlen,
        tail_room,
        &mut best,
        &mut best_sc,
        &mut best_exact,
    );
    best
}

/// 档位布局反解结果
#[derive(Debug, Clone, PartialEq)]
pub struct Layout {
    pub segs: Vec<char>,
    pub n_pps: usize,
    pub n_spr: usize,
    pub pad: usize,
    pub len: usize,
    /// 与档位头不一致之处，如 `ppslen 2->1`；为空表示头部自洽
    pub fixed: String,
}

/// 按「字节总数必须刚好用尽」反解布局
pub fn solve_layout(
    a: &[u8],
    fixlen: usize,
    epr_fix: usize,
    avs_len: usize,
    head_pps: usize,
    head_spr: usize,
    head_spr_idx: usize,
) -> Option<Layout> {
    let need = fixlen * 3 + epr_fix * 3 + avs_len * 4;
    if a.is_empty() || need > a.len() {
        return None;
    }
    let mut best: Option<(f64, Vec<char>, usize, usize, usize, usize)> = None;

    for pad in 0..=48usize {
        if a.len() < pad + need {
            break;
        }
        let len = a.len() - pad;
        let r = len - need;
        for n_spr in 0..=4usize {
            let rest_signed = r as i64 - (n_spr * 4) as i64;
            if rest_signed < 0 {
                break;
            }
            let rest = rest_signed as usize;
            if rest % 5 != 0 {
                continue;
            }
            let n_pps = rest / 5;
            for at in 0..=n_pps {
                let mut segs: Vec<char> = Vec::new();
                for _ in 0..fixlen {
                    segs.push('f');
                }
                for p in 0..n_pps {
                    if p == at {
                        for _ in 0..n_spr {
                            segs.push('s');
                        }
                    }
                    segs.push('p');
                }
                if at == n_pps {
                    for _ in 0..n_spr {
                        segs.push('s');
                    }
                }
                for _ in 0..epr_fix {
                    segs.push('e');
                }
                for _ in 0..avs_len {
                    segs.push('a');
                }

                let mut o = 0usize;
                let mut sc: f64 = 0.0;
                let mut bad = false;
                for &sg in &segs {
                    match sg {
                        'f' | 'e' => o += 3,
                        'a' => o += 4,
                        's' | 'p' => {
                            let v = if sg == 's' {
                                score_spr_seq(a, o)
                            } else {
                                score_pps_seq(a, o)
                            };
                            match v {
                                Some(v) => {
                                    sc += v as f64;
                                    o += if sg == 's' { 4 } else { 5 };
                                }
                                None => {
                                    bad = true;
                                    break;
                                }
                            }
                        }
                        _ => unreachable!(),
                    }
                }
                if bad || o != len {
                    continue;
                }
                if n_pps == head_pps && n_spr == head_spr {
                    sc += 4.0;
                }
                if n_spr > 0 && head_spr_idx >= fixlen && head_spr_idx - fixlen == at {
                    sc += 3.0;
                }
                if n_spr > 0 && at == 0 {
                    sc += 1.0;
                }
                sc -= pad as f64 * 0.5;
                if best.as_ref().map_or(true, |b| sc > b.0) {
                    best = Some((sc, segs, n_pps, n_spr, pad, len));
                }
            }
        }
    }

    let (_, segs, n_pps, n_spr, pad, len) = best?;
    let mut diff: Vec<String> = Vec::new();
    if n_pps != head_pps {
        diff.push(format!("ppslen {}->{}", head_pps, n_pps));
    }
    if n_spr != head_spr {
        diff.push(format!("sprCnt {}->{}", head_spr, n_spr));
    }
    Some(Layout {
        segs,
        n_pps,
        n_spr,
        pad,
        len,
        fixed: diff.join("，"),
    })
}

/// 解析结果
#[derive(Debug, Clone, PartialEq)]
pub struct Tiers {
    pub rows: Vec<TierRow>,
    pub max_w: f32,
    /// 长度是否完全吻合
    pub ok: bool,
    /// 是否走了字节反解
    pub solved: bool,
    pub fixed: String,
    pub n_pps: usize,
    pub n_spr: usize,
}

/// 档位表解析。`a` = 数据段去掉 3 字节头之后的部分。
pub fn parse_pd_tiers(a: &[u8], h: Head) -> Tiers {
    let fixlen = h.fixlen as usize;
    let epr_fix = h.epr_fix as usize;
    let avs_len = h.avs_len as usize;
    let mut max_w: f32 = 0.0;

    let lay = solve_layout(
        a,
        fixlen,
        epr_fix,
        avs_len,
        h.ppslen as usize,
        h.spr_cnt as usize,
        h.spr_idx as usize,
    );

    let (segs, solved, n_pps, n_spr) = match &lay {
        Some(l) => (l.segs.clone(), true, l.n_pps, l.n_spr),
        None => {
            // 退回按档位头字面值切分
            let mut segs: Vec<char> = Vec::new();
            for _ in 0..fixlen {
                segs.push('f');
            }
            let tail = epr_fix * 3 + avs_len * 4;
            let head_pps = h.ppslen as usize;
            let head_spr = h.spr_cnt as usize;
            let set = if head_spr > 0 {
                spr_slots(a, fixlen, head_pps, head_spr, Some(tail))
            } else {
                Some(vec![])
            };
            let mut spr_set: Vec<usize> = match set {
                Some(s) if s.len() == head_spr => s,
                _ => {
                    let idx = h.spr_idx as usize;
                    let base = if idx >= fixlen && idx < fixlen + head_pps + head_spr {
                        idx
                    } else {
                        fixlen
                    };
                    (0..head_spr)
                        .filter(|j| base + j < fixlen + head_pps + head_spr)
                        .map(|j| base + j)
                        .collect()
                }
            };
            spr_set.sort_unstable();
            let region = head_pps + head_spr;
            for k in 0..region {
                segs.push(if spr_set.contains(&(fixlen + k)) { 's' } else { 'p' });
            }
            for _ in 0..epr_fix {
                segs.push('e');
            }
            for _ in 0..avs_len {
                segs.push('a');
            }
            (segs, false, head_pps, head_spr)
        }
    };

    let mut rows: Vec<TierRow> = Vec::new();
    let mut o = 0usize;
    let mut ok = true;
    let (mut fix_idx, mut pps_idx, mut epr_idx, mut avs_idx) = (0u32, 0u32, 0u32, 0u32);

    for &sg in &segs {
        match sg {
            'f' | 'e' => {
                if o + 3 > a.len() {
                    ok = false;
                    break;
                }
                let volt = a[o] as u32;
                let cur = u16_le(a, o + 1) as u32;
                let mut r = TierRow::base("");
                if sg == 'f' {
                    fix_idx += 1;
                    r.tag = format!("Fix{}", fix_idx);
                } else {
                    epr_idx += 1;
                    r.tag = format!("EPR{}", epr_idx);
                }
                r.v = volt * 1000;
                r.i = cur;
                r.vmin = volt * 1000;
                r.vmax = volt * 1000;
                r.imin = 0;
                r.imax = cur;
                r.adj = false;
                r.w = volt as f32 * cur as f32 / 1000.0;
                if r.w.is_finite() && r.w > max_w {
                    max_w = r.w;
                }
                rows.push(r);
                o += 3;
            }
            's' => {
                if o + 4 > a.len() {
                    ok = false;
                    break;
                }
                let raw0 = u16_le(a, o);
                let raw1 = u16_le(a, o + 2);
                // 固件按 10mA 单位上报（650 → 6.50A）；规范只允许 3A/5A，就近收敛
                let a0 = spr_cur_norm(raw0 as u32 * 10, false);
                let a1 = spr_cur_norm(raw1 as u32 * 10, false);
                let mut r = TierRow::base("SPRAVS");
                r.v = 20000;
                r.i = a1;
                r.vmin = 9000;
                r.vmax = 20000;
                r.imin = 3000;
                r.imax = a0.max(a1);
                r.adj = true;
                r.vs = 100;
                r.is = 1000;
                r.segs = Some(vec![[9000, 15000, a0], [15000, 20000, a1]]);
                let w0 = 15.0 * a0 as f32 / 1000.0;
                let w1 = 20.0 * a1 as f32 / 1000.0;
                r.w = w0.max(w1);
                if w0.is_finite() && w0 > max_w {
                    max_w = w0;
                }
                if w1.is_finite() && w1 > max_w {
                    max_w = w1;
                }
                rows.push(r);
                o += 4;
            }
            'p' => {
                if o + 5 > a.len() {
                    ok = false;
                    break;
                }
                let vmin = a[o] as u32 * 100;
                let vmax = u16_le(a, o + 1) as u32;
                let imax = u16_le(a, o + 3) as u32;
                pps_idx += 1;
                let mut r = TierRow::base(&format!("PPS{}", pps_idx));
                r.v = vmax;
                r.i = imax;
                r.vmin = vmin;
                r.vmax = vmax;
                r.imin = 30;
                r.imax = imax;
                r.adj = true;
                r.w = vmax as f32 / 1000.0 * imax as f32 / 1000.0;
                if r.w.is_finite() && r.w > max_w {
                    max_w = r.w;
                }
                rows.push(r);
                o += 5;
            }
            _ => {
                // 'a' → AVS
                if o + 4 > a.len() {
                    ok = false;
                    break;
                }
                let vmin = a[o] as u32 * 1000;
                let vmax = u16_le(a, o + 1) as u32;
                let pw = a[o + 3] as u32;
                avs_idx += 1;
                let mut r = TierRow::base(&format!("AVS{}", avs_idx));
                r.v = vmax;
                // EPR AVS 电流固定 5A；PDP 只用于限功率，绝不是用来算电流的
                r.i = 5000;
                r.vmin = vmin;
                r.vmax = vmax;
                r.imin = 3000;
                r.imax = 5000;
                r.adj = true;
                r.pw = Some(pw);
                r.i_flat = true;
                r.w = pw as f32;
                if (pw as f32) > max_w {
                    max_w = pw as f32;
                }
                rows.push(r);
                o += 4;
            }
        }
    }

    // Some EPR devices put an EPR 28V/5A fixed step into the AVS tail and report
    // avsLen=1.  A real AVS must have vmin < vmax; bytes [28, 0x88, 0x13] are
    // exactly the fixed record [28V, 5000mA].  Without this check it renders as
    // the nonsensical "AVS1 28.00–5.00V 5.00A" and is sorted with PPS.
    // Reclassify only impossible ranges, so genuine AVS rows are untouched.
    let mut next_epr = rows.iter()
        .filter_map(|row| row.tag.strip_prefix("EPR").and_then(|n| n.parse::<u32>().ok()))
        .max().unwrap_or(0).saturating_add(1);
    for row in rows.iter_mut() {
        if row.tag.starts_with("AVS") && row.adj && row.vmin > row.vmax
            && row.vmin >= 15_000 && row.vmin % 1_000 == 0
            && (500..=10_000).contains(&row.vmax)
        {
            let fixed_voltage = row.vmin;
            let fixed_current = row.vmax; // 原 AVS vmax 字段在这里实为 EPR fixed 的电流 mA
            row.tag = format!("EPR{next_epr}");
            next_epr += 1;
            row.v = fixed_voltage;
            row.i = fixed_current;
            row.vmin = fixed_voltage;
            row.vmax = fixed_voltage;
            row.imin = 0;
            row.imax = fixed_current;
            row.adj = false;
            row.w = fixed_voltage as f32 * fixed_current as f32 / 1_000_000.0;
            row.pw = None;
            row.segs = None;
            row.rail_i = None;
            row.i_flat = false;
            if row.w.is_finite() && row.w > max_w { max_w = row.w; }
        }
    }

    let fixed = lay.as_ref().map(|l| l.fixed.clone()).unwrap_or_default();
    Tiers {
        rows,
        max_w,
        ok,
        solved,
        fixed,
        n_pps,
        n_spr,
    }
}

/// UFCS 诱骗档位表：0x15 数据段是 12 字节一档的 Output_Capabilities 数组，
/// **不是 PD 的 3 字节 Fix/5 字节 PPS 布局**。每档 u16 LE:
/// `[vmin mV][vmax mV][imin mA][imax mA][vstep mV][istep mA]`。
/// 与抓包页的 UFCS Output_Capabilities 解析一致；不能丢给 parse_pd_tiers，
/// 否则会读出 42V/136V/248V 之类的垃圾 Fix 档。
pub fn parse_ufcs_tiers(data: &[u8]) -> Option<Tiers> {
    if data.len() < 12 || data.len() % 12 != 0 { return None; }
    let total = data.len() / 12;
    let mut rows = Vec::with_capacity(total);
    let mut max_w: f32 = 0.0;
    for k in 0..total {
        let o = k * 12;
        let vmin = u16_le(data, o) as u32;
        let vmax = u16_le(data, o + 2) as u32;
        let imin = u16_le(data, o + 4) as u32;
        let imax = u16_le(data, o + 6) as u32;
        // Android reference pdUfcsInfoIn: missing/zero step falls back to 100 mV / 50 mA,
        // min current floor 30 mA, invalid range skipped rather than sent to device.
        let vs = match u16_le(data, o + 8) as u32 { 0 => 100, value => value };
        let is = match u16_le(data, o + 10) as u32 { 0 => 50, value => value };
        if vmax <= vmin || vmax > 30_000 || imax < imin || imax < 30 { continue; }
        let tag = if total > 1 { format!("U{}", k + 1) } else { "可调".to_string() };
        let mut r = TierRow::base(&tag);
        r.v = vmax.min(vmin.max(5_000));
        r.i = imax;
        r.vmin = vmin;
        r.vmax = vmax;
        r.imin = imin.max(30);
        r.imax = imax;
        r.adj = true;
        r.vs = vs;
        r.is = is;
        r.w = vmax as f32 * imax as f32 / 1_000_000.0;
        if r.w.is_finite() && r.w > max_w { max_w = r.w; }
        rows.push(r);
    }
    if rows.is_empty() { return None; }
    Some(Tiers { rows, max_w, ok: true, solved: false, fixed: String::new(), n_pps: total, n_spr: 0 })
}

/// 该电压下允许的最大电流（mV → mA）
///
/// ★ AVS：电流是**规范固定的档位**，不随电压变化。绝不做 PDP÷V 的逐点计算 ——
///   那样 15V 能推出 16A、8V 能推出 12.5A，全是不存在的档位。
pub fn imax_at(t: &TierRow, v_mv: u32) -> u32 {
    // VFC 的两段电流轨优先（与 JS 的 railI 分支同序）
    if let Some(rails) = &t.rail_i {
        for r in rails {
            if v_mv <= r[0] {
                return r[1];
            }
        }
        if let Some(last) = rails.last() {
            return last[1];
        }
    }
    if let Some(segs) = &t.segs {
        for s in segs {
            if v_mv <= s[1] {
                return s[2];
            }
        }
        if let Some(last) = segs.last() {
            return last[2];
        }
    }
    if t.i_flat {
        return if t.imax > 0 { t.imax } else { 5000 };
    }
    if let Some(pw) = t.pw {
        if v_mv > 0 {
            let by_pw = (pw as f32 * 1000.0 / (v_mv as f32 / 1000.0)).round() as u32;
            return by_pw;
        }
    }
    t.imax
}

/// 内置档位（不走 0x15 的协议：QC2.0 / FCP / AFC / QC3.0 / QC3+ / SVOOC）
pub fn builtin_tiers(proto: u8) -> Vec<TierRow> {
    const FIXED_QC2: [u32; 4] = [5000, 9000, 12000, 20000];
    const FIXED_FCP_AFC: [u32; 3] = [5000, 9000, 12000];
    let fixed: &[u32] = match proto {
        5 => &FIXED_QC2,
        11 | 12 => &FIXED_FCP_AFC,
        _ => &[],
    };
    if !fixed.is_empty() {
        return fixed
            .iter()
            .enumerate()
            .map(|(i, &mv)| {
                let mut r = TierRow::base(&format!("Fix{}", i + 1));
                r.v = mv;
                r.vmin = mv;
                r.vmax = mv;
                r.no_i = true;
                r
            })
            .collect();
    }
    // (vlo, vhi, vstep, vdefault)
    let adj: Option<(u32, u32, u32, u32)> = match proto {
        6 => Some((3600, 20000, 200, 5000)),
        7 => Some((3600, 20000, 20, 5000)),
        13 => Some((5000, 11000, 1000, 10000)),
        _ => None,
    };
    match adj {
        Some((vlo, vhi, vs, vdef)) => {
            let mut r = TierRow::base("可调");
            r.v = vdef;
            r.vmin = vlo;
            r.vmax = vhi;
            r.vs = vs;
            r.adj = true;
            r.no_i = true;
            vec![r]
        }
        None => vec![],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mkfix(v: u8, i: u16) -> Vec<u8> {
        vec![v, (i & 0xFF) as u8, (i >> 8) as u8]
    }
    fn mkpps(vmin: u16, vmax: u16, i: u16) -> Vec<u8> {
        vec![
            (vmin / 100) as u8,
            (vmax & 0xFF) as u8,
            (vmax >> 8) as u8,
            (i & 0xFF) as u8,
            (i >> 8) as u8,
        ]
    }
    fn mkspr(a: u16, b: u16) -> Vec<u8> {
        vec![(a & 0xFF) as u8, (a >> 8) as u8, (b & 0xFF) as u8, (b >> 8) as u8]
    }
    fn mkavs(vmin: u8, vmax: u16, pw: u8) -> Vec<u8> {
        vec![vmin, (vmax & 0xFF) as u8, (vmax >> 8) as u8, pw]
    }
    fn fix5() -> Vec<u8> {
        let mut v = Vec::new();
        for (volt, cur) in [(5u8, 3000u16), (9, 3000), (12, 3000), (15, 3000), (20, 2250)] {
            v.extend(mkfix(volt, cur));
        }
        v
    }
    fn head(fixlen: u8, ppslen: u8, spr: u8, spr_idx: u8, eprlen: u8, avs: u8) -> Head {
        Head {
            fixlen: fixlen as u32,
            ppslen: ppslen as u32,
            spr_cnt: spr as u32,
            spr_idx: spr_idx as u32,
            epr_fix: eprlen.saturating_sub(avs) as u32,
            avs_len: avs as u32,
        }
    }

    #[test]
    fn spr_located_regardless_of_header_index() {
        for idx in [0u8, 5, 6, 15] {
            let mut body = fix5();
            body.extend(mkspr(650, 500));
            let r = parse_pd_tiers(&body, head(5, 0, 1, idx, 0, 0));
            assert_eq!(r.rows.len(), 6, "sprIdx={} 时档位数应仍为 6", idx);
            assert_eq!(r.rows.iter().filter(|x| x.tag == "SPRAVS").count(), 1);
            assert_eq!(r.rows.iter().filter(|x| x.tag.starts_with("Fix")).count(), 5);
        }
    }

    #[test]
    fn header_lies_but_bytes_decode() {
        // 固件把 SPRAVS 计入 ppslen
        let mut body = fix5();
        body.extend(mkpps(3300, 11000, 5000));
        body.extend(mkspr(650, 500));
        let r = parse_pd_tiers(&body, head(5, 2, 0, 0, 0, 0));
        let n_spr = r.rows.iter().filter(|x| x.tag == "SPRAVS").count();
        assert_eq!(
            n_spr, 1,
            "必须靠字节反解找回 SPRAVS，实得 {} 个：{:?}",
            n_spr,
            r.rows.iter().map(|x| x.tag.clone()).collect::<Vec<_>>()
        );
        assert!(!r.fixed.is_empty(), "头部与反解不一致时必须留下差异说明");
    }

    #[test]
    fn pure_pps_never_invents_spravs() {
        let mut body = fix5();
        body.extend(mkpps(3300, 11000, 5000));
        body.extend(mkpps(3300, 21000, 3000));
        let r = parse_pd_tiers(&body, head(5, 2, 0, 0, 0, 0));
        assert_eq!(r.rows.iter().filter(|x| x.tag == "SPRAVS").count(), 0);
        assert_eq!(r.rows.iter().filter(|x| x.tag.starts_with("PPS")).count(), 2);
    }

    #[test]
    fn spravs_current_converges_to_3a_or_5a() {
        assert_eq!(spr_cur_norm(6500, false), 5000);
        assert_eq!(spr_cur_norm(3000, false), 3000);
        assert_eq!(spr_cur_norm(0, false), 5000);
        assert_eq!(spr_cur_norm(12000, true), 5000);
    }

    #[test]
    fn avs_current_is_flat() {
        let mut body = fix5();
        body.extend(mkavs(9, 20000, 100));
        let r = parse_pd_tiers(&body, head(5, 0, 0, 0, 1, 1));
        let avs = r.rows.iter().find(|x| x.tag.starts_with("AVS")).expect("应有 AVS 档");
        for v in [8000u32, 12000, 15000, 20000] {
            assert_eq!(imax_at(avs, v), 5000, "AVS 在 {}mV 处电流应恒为 5A", v);
        }
    }

    #[test]
    fn inverted_avs_range_is_reclassified_as_epr_fixed_28v_5a() {
        let mut body = fix5();
        body.extend(mkpps(3300, 11000, 5000));
        // EPR 固定档的 3 字节 [28V, 5000mA] 被固件算进 avsLen 后，按 AVS 4 字节
        // 布局读会得到 vmin=28、vmax=5000mV、PDP=0，即界面上的 “AVS1 28–5V”。
        body.extend([28, 0x88, 0x13, 0x00]);
        let r = parse_pd_tiers(&body, head(5, 1, 0, 0, 1, 1));
        let epr = r.rows.iter().find(|row| row.tag == "EPR1").expect("应识别为 EPR 固定档");
        assert!(!epr.adj);
        assert_eq!((epr.v, epr.i, epr.vmin, epr.vmax, epr.imin, epr.imax), (28_000, 5_000, 28_000, 28_000, 0, 5_000));
        assert!((epr.w - 140.0).abs() < 0.01);
        assert!(r.rows.iter().all(|row| !row.tag.starts_with("AVS")), "cannot remain a mixed-in AVS row");
        assert!(r.max_w >= 140.0);
    }

    #[test]
    fn ufcs_12_byte_ranges_are_not_parsed_as_pd_fix_tiers() {
        fn entry(vmin: u16, vmax: u16, imin: u16, imax: u16, vs: u16, is: u16) -> Vec<u8> {
            let mut v = Vec::with_capacity(12);
            for x in [vmin, vmax, imin, imax, vs, is] { v.extend_from_slice(&x.to_le_bytes()); }
            v
        }
        let mut data = entry(5000, 11000, 300, 5000, 100, 50);
        data.extend(entry(5000, 21000, 300, 3100, 100, 50));
        data.extend(entry(3300, 16000, 0, 5000, 0, 0));
        let t = parse_ufcs_tiers(&data).expect("valid UFCS output capabilities");
        assert_eq!(t.rows.len(), 3);
        assert_eq!((t.rows[0].tag.as_str(), t.rows[0].vmin, t.rows[0].vmax, t.rows[0].imin, t.rows[0].imax),
            ("U1", 5000, 11000, 300, 5000));
        assert_eq!((t.rows[1].tag.as_str(), t.rows[1].vmax, t.rows[1].imax), ("U2", 21000, 3100));
        assert_eq!((t.rows[2].vmin, t.rows[2].vmax, t.rows[2].vs, t.rows[2].is), (3300, 16000, 100, 50),
            "zero step falls back to 100mV / 50mA");
        assert!(t.rows.iter().all(|row| row.adj && row.vmin < row.vmax));
        assert!((t.max_w - 80.0).abs() < 0.01);
        let bad = entry(12000, 5000, 500, 3000, 100, 50);
        assert!(parse_ufcs_tiers(&bad).is_none(), "inverted range must not be sent as a tier");
    }
}
