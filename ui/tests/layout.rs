//! Layout geometry and focus navigation (#652).
use lichen_ui::*;

#[test]
fn vstack_steps_by_height_and_gap() {
    let mut v = VStack::new(10, 20, 100, 6);
    assert_eq!(v.next(30), Rect::new(10, 20, 100, 30));
    assert_eq!(v.next(10), Rect::new(10, 56, 100, 10));
    assert_eq!(v.y(), 72);
}

#[test]
fn grid_cells_row_major_with_gaps() {
    let g = Grid::new(Rect::new(10, 10, 300, 200), 3, 2, 6);
    assert_eq!(g.len(), 6);
    assert_eq!(g.cell(0), Rect::new(10, 10, 96, 97));
    assert_eq!(g.cell(1), Rect::new(112, 10, 96, 97));
    assert_eq!(g.cell(5), Rect::new(214, 113, 96, 97));
    // Cells never overlap and never leave the area.
    for i in 0..6 {
        for j in 0..i {
            assert!(g.cell(i).intersect(g.cell(j)).is_empty());
        }
        assert_eq!(g.cell(i).intersect(g.area), g.cell(i));
    }
    assert_eq!(g.cell(6), Rect::EMPTY);
    assert!(Grid::new(Rect::new(0, 0, 10, 10), 0, 3, 1).is_empty());
}

#[test]
fn rect_union_and_intersect() {
    let a = Rect::new(0, 0, 10, 10);
    let b = Rect::new(5, 20, 10, 10);
    assert_eq!(a.union(b), Rect::new(0, 0, 15, 30));
    assert_eq!(a.union(Rect::EMPTY), a);
    assert_eq!(Rect::EMPTY.union(b), b);
    assert!(a.intersect(b).is_empty());
    assert_eq!(a.intersect(Rect::new(8, 8, 10, 10)), Rect::new(8, 8, 2, 2));
}

fn grid_items() -> Vec<(u16, Rect)> {
    let g = Grid::new(Rect::new(0, 0, 300, 200), 3, 2, 6);
    (0..6).map(|i| (i as u16, g.cell(i))).collect()
}

#[test]
fn grid_navigation_and_wrap() {
    let it = grid_items();
    assert_eq!(navigate(&it, 0, Key::Right), 1);
    assert_eq!(navigate(&it, 1, Key::Down), 4);
    assert_eq!(navigate(&it, 4, Key::Left), 3);
    assert_eq!(navigate(&it, 3, Key::Up), 0);
    // Wrap: off the right edge to the start of the same row, off the bottom to the top of the column.
    assert_eq!(navigate(&it, 2, Key::Right), 0);
    assert_eq!(navigate(&it, 5, Key::Right), 3);
    assert_eq!(navigate(&it, 0, Key::Left), 2);
    assert_eq!(navigate(&it, 4, Key::Down), 1);
    assert_eq!(navigate(&it, 1, Key::Up), 4);
}

#[test]
fn list_navigation_wraps_vertically_and_ignores_sideways() {
    let it: Vec<_> = (0..4u16).map(|i| (i, Rect::new(0, i as i32 * 50, 200, 44))).collect();
    assert_eq!(navigate(&it, 0, Key::Down), 1);
    assert_eq!(navigate(&it, 3, Key::Down), 0);
    assert_eq!(navigate(&it, 0, Key::Up), 3);
    assert_eq!(navigate(&it, 2, Key::Left), 2);
    assert_eq!(navigate(&it, 2, Key::Right), 2);
}

#[test]
fn enter_back_and_unknown_focus_do_not_move() {
    let it = grid_items();
    assert_eq!(navigate(&it, 2, Key::Enter), 2);
    assert_eq!(navigate(&it, 2, Key::Back), 2);
    assert_eq!(navigate(&it, 99, Key::Down), 99);
    assert_eq!(navigate(&[], NONE, Key::Down), NONE);
}

#[test]
fn single_widget_stays() {
    let it = [(7u16, Rect::new(0, 0, 10, 10))];
    for k in [Key::Up, Key::Down, Key::Left, Key::Right] {
        assert_eq!(navigate(&it, 7, k), 7);
    }
}
