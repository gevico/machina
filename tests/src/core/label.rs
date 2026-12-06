use machina_accel::ir::label::*;
use machina_accel::x86_64::regs::LABEL_KIND_REL32;

#[test]
fn label_new() {
    let l = Label::new(0);
    assert_eq!(l.id, 0);
    assert!(!l.present);
    assert!(!l.has_value);
    assert!(l.uses.is_empty());
}

#[test]
fn label_add_use() {
    let mut l = Label::new(1);
    l.add_use(LabelUse {
        offset: 100,
        kind: LABEL_KIND_REL32,
    });
    l.add_use(LabelUse {
        offset: 200,
        kind: LABEL_KIND_REL32,
    });
    assert_eq!(l.uses.len(), 2);
    assert_eq!(l.uses[0].offset, 100);
    assert_eq!(l.uses[1].offset, 200);
    assert!(l.has_pending_uses());
}

#[test]
fn label_resolve() {
    let mut l = Label::new(2);
    l.add_use(LabelUse {
        offset: 50,
        kind: LABEL_KIND_REL32,
    });
    assert!(l.has_pending_uses());

    l.set_value(300);
    assert!(l.present);
    assert!(l.has_value);
    assert_eq!(l.value, 300);
    assert!(!l.has_pending_uses());
}

#[test]
fn label_no_uses_not_pending() {
    let l = Label::new(3);
    assert!(!l.has_pending_uses());
}

#[test]
fn label_reloc_kind() {
    let u = LabelUse {
        offset: 42,
        kind: LABEL_KIND_REL32,
    };
    assert_eq!(u.kind, LABEL_KIND_REL32);
    assert_eq!(u.offset, 42);
}
