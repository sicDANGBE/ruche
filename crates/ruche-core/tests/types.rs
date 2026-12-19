use ruche_core::{Cpu, Memory, Name, NamespacePath};

#[test]
fn quantity_parsing() {
    assert_eq!("500m".parse::<Cpu>().unwrap(), Cpu(500));
    assert_eq!("2".parse::<Cpu>().unwrap(), Cpu(2000));
    assert_eq!("512Mi".parse::<Memory>().unwrap(), Memory(536_870_912));
    assert_eq!("1Gi".parse::<Memory>().unwrap(), Memory(1 << 30));
    assert_eq!("4096".parse::<Memory>().unwrap(), Memory(4096));
    let err = "1.5Gi".parse::<Memory>().unwrap_err();
    assert_eq!(err.code(), "R0110");
    assert!("abc".parse::<Cpu>().is_err());
    assert!("0m".parse::<Cpu>().is_err());
}

#[test]
fn name_rules() {
    assert!("n8n".parse::<Name>().is_ok());
    assert!("a-b-9".parse::<Name>().is_ok());
    assert!("".parse::<Name>().is_err());
    assert!("Maj".parse::<Name>().is_err());
    assert!("a_b".parse::<Name>().is_err());
    assert!("x".repeat(33).parse::<Name>().is_err());
}

#[test]
fn namespace_paths() {
    let p: NamespacePath = "maison/automatisation".parse().unwrap();
    assert_eq!(p.depth(), 2);
    assert_eq!(p.parent().unwrap().to_string(), "maison");
    assert!("a/b/c".parse::<NamespacePath>().is_err());
    assert!("plateforme".parse::<NamespacePath>().unwrap().is_platform());
    assert!("a//b".parse::<NamespacePath>().is_err());
    assert!(p.is_within(&"maison".parse().unwrap()));
    assert!(!p.is_within(&"autre".parse().unwrap()));
}
