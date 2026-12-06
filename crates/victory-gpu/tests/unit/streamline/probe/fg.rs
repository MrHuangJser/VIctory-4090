use super::*;
#[test] fn settings_success_is_not_generated_output(){
    let all=|n:u64,len:usize|vec![n;len];
    assert!(accept(2,80,&all(1,80),0,None).is_err());
    assert!(accept(6,80,&all(1,80),0,None).is_err());
    assert_eq!(accept(2,80,&all(2,80),0,Some(160)).as_deref(),Ok("none"));
    assert!(accept(6,80,&all(6,80),0,Some(480)).is_ok());
    assert!(accept(0,1,&all(1,80),0,None).is_err());
    assert!(accept(0,0,&all(1,80),0,None).is_ok());
    assert!(accept(2,80,&all(2,80),8,None).is_err());
    assert!(accept(2,79,&all(2,80),0,None).is_err());
}
#[test] fn one_short_pause_is_the_plane_promotion(){
    let mut d=vec![4u64;110];
    d[28..35].fill(1);
    assert_eq!(accept(4,110,&d,0,Some(419)).as_deref(),Ok("7@28"));
    assert!(accept(4,110,&d,0,Some(300)).is_err(), "DXGI disagrees");
    assert!(accept(4,110,&d,0,Some(411)).is_ok(), "DXGI a little behind");
    assert!(accept(4,110,&d,0,Some(110)).is_err(), "DXGI saw no generated frames");
    assert!(accept(4,110,&d,0,Some(428)).is_err(), "DXGI far above the SDK");
    assert!(accept(6,110,&vec![6;110],0,Some(607)).is_ok(), "6x windowed shortfall seen on RTX 5090");
    let mut e=d.clone(); e[0]=1; e[109]=1;
    assert_eq!(accept(4,110,&e,0,None).as_deref(),Ok("7@28"), "boundary lag at both ends");
    d[60]=1;
    assert!(accept(4,110,&d,0,None).is_err(), "a second pause");
    let mut d=vec![2u64;110];
    d[10..21].fill(1);
    assert!(accept(2,110,&d,0,None).is_err(), "pause longer than MAX_PAUSE");
    d[10..21].fill(2); d[50]=3;
    assert!(accept(2,110,&d,0,None).is_err(), "partial multiplier");
}
