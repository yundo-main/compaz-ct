//! 화면 끝에서 마우스를 넘기고 돌려받는 계산. 운영체제와 상관없는 부분이다.

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

/// 모니터 전체를 감싸는 크기
pub fn union(screens: &[Rect]) -> Rect {
    let mut it = screens.iter();
    let first = it.next().copied().unwrap_or(Rect { x: 0.0, y: 0.0, w: 1.0, h: 1.0 });
    it.fold(first, |a, b| {
        let (x, y) = (a.x.min(b.x), a.y.min(b.y));
        Rect { x, y, w: (a.x + a.w).max(b.x + b.w) - x, h: (a.y + a.h).max(b.y + b.h) - y }
    })
}

fn ratio(y: f64, all: Rect) -> f64 {
    ((y - all.y) / (all.h - 1.0).max(1.0)).clamp(0.0, 1.0)
}

/// 상대가 `right`쪽에 있을 때, 이 위치에서 `dx`만큼 더 밀면 넘어가는지. 넘어가면 높이 비율을 준다
pub fn leaving(x: f64, y: f64, dx: i32, all: Rect, right: bool) -> Option<f64> {
    let at_edge = if right { x >= all.x + all.w - 1.5 && dx > 0 } else { x <= all.x + 0.5 && dx < 0 };
    at_edge.then(|| ratio(y, all))
}

/// 돌려받은 마우스를 놓을 자리. 끝에서 조금 안쪽에 둬서 바로 다시 넘어가지 않게 한다
pub fn entry(all: Rect, ratio: f64, on_left: bool) -> (f64, f64) {
    let x = if on_left { all.x + 2.0 } else { all.x + all.w - 3.0 };
    (x, all.y + ratio.clamp(0.0, 1.0) * (all.h - 1.0))
}

/// 모니터 밖으로 나간 위치를 가장 가까운 모니터 안으로 옮긴다
pub fn clamp(x: f64, y: f64, screens: &[Rect]) -> (f64, f64) {
    screens
        .iter()
        .map(|r| (x.clamp(r.x, r.x + r.w - 1.0), y.clamp(r.y, r.y + r.h - 1.0)))
        .min_by(|a, b| {
            let d = |p: &(f64, f64)| (p.0 - x).powi(2) + (p.1 - y).powi(2);
            d(a).total_cmp(&d(b))
        })
        .unwrap_or((x, y))
}

#[cfg(test)]
mod tests {
    use super::*;

    const TWO: [Rect; 2] = [Rect { x: 0.0, y: 0.0, w: 1000.0, h: 800.0 }, Rect { x: 1000.0, y: 200.0, w: 500.0, h: 400.0 }];

    #[test]
    fn crosses_only_at_the_outer_edge() {
        let all = union(&TWO);
        assert_eq!(all, Rect { x: 0.0, y: 0.0, w: 1500.0, h: 800.0 });
        assert_eq!(leaving(999.0, 300.0, 5, all, true), None, "두 모니터 사이");
        assert!(leaving(1499.0, 300.0, 5, all, true).is_some());
        assert_eq!(leaving(1499.0, 300.0, -5, all, true), None, "안쪽으로 움직임");
        assert_eq!(leaving(0.0, 0.0, -1, all, false), Some(0.0));
        let (x, y) = entry(all, 1.0, false);
        assert_eq!(leaving(x, y, 5, all, true), None, "돌아온 자리에서 바로 넘어가지 않음");
    }

    #[test]
    fn stays_on_a_screen() {
        assert_eq!(clamp(1200.0, 50.0, &TWO), (1200.0, 200.0));
        assert_eq!(clamp(-50.0, 900.0, &TWO), (0.0, 799.0));
    }
}
