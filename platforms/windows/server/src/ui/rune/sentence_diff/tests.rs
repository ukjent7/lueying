use super::*;

const BASE: &str = "请问他家的联系电话到底是多少";
const OTHER: &str = "请问他家的联系邮箱到底是多少";

#[test]
fn only_marks_a_small_shared_sentence_change() {
    let range = difference(BASE, OTHER).unwrap();
    assert_eq!(&OTHER[range], "邮箱");
    assert!(difference(BASE, BASE).is_none());
    assert!(difference(BASE, "今晚有空一起去看电影吗").is_none());
    assert!(difference(BASE, "请问他家的联A邮箱到底是多少").is_none());
}

#[test]
fn narrow_labels_keep_the_changed_glyphs_not_the_middle_ellipsis() {
    let (label, range) =
        visible_label(OTHER, difference(BASE, OTHER), 60.0, 10.0, &panel::Estimate);
    assert!(label.starts_with(ELLIPSIS) && label.ends_with(ELLIPSIS));
    assert_eq!(&label[range.unwrap()], "邮箱");
    assert!(panel::Estimate.width(&label, 10.0) <= 60.0);
    let (label, range) =
        visible_label(OTHER, difference(BASE, OTHER), 10.0, 10.0, &panel::Estimate);
    assert_eq!(label, panel::ellipsize(OTHER, 10.0, 10.0, &panel::Estimate));
    assert!(range.is_none());
}
