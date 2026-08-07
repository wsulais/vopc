fn main() -> anyhow::Result<()> {
    for p in std::env::args().skip(1) {
        let r = copc_rs::CopcReader::from_path(&p)?;
        let h = r.header();
        let b = h.bounds();
        let c = r.copc_info();
        println!("{p}");
        println!("  points   {}", h.number_of_points());
        println!("  format   {:?}", h.point_format());
        println!("  bounds   x[{:.2},{:.2}] y[{:.2},{:.2}] z[{:.2},{:.2}]",
            b.min.x, b.max.x, b.min.y, b.max.y, b.min.z, b.max.z);
        println!("  copc     center=({:.2},{:.2},{:.2}) halfsize={:.2} spacing={:.4}",
            c.center.x, c.center.y, c.center.z, c.halfsize, c.spacing);
        println!("  entries  {}", r.num_entries());
        let mut lv: std::collections::BTreeMap<i32, (usize, i64)> = Default::default();
        for (k, e) in r.entries() {
            let slot = lv.entry(k.level).or_default();
            slot.0 += 1;
            slot.1 += i64::from(e.point_count);
        }
        for (level, (n, pts)) in &lv {
            println!("    level {level:>3}: {n:>6} nodes, {pts:>14} points");
        }
        let mut r = r;
        for (label, lod) in [
            ("All", copc_rs::LodSelection::All),
            ("Level(0)", copc_rs::LodSelection::Level(0)),
            ("Level(1)", copc_rs::LodSelection::Level(1)),
            ("Level(2)", copc_rs::LodSelection::Level(2)),
            ("LevelMinMax(0,4)", copc_rs::LodSelection::LevelMinMax(0, 4)),
        ] {
            let it = r.points(lod, copc_rs::BoundsSelection::All)?;
            let hint = it.size_hint().0;
            let got = it.take(5).count();
            println!("  {label:<18} size_hint={hint:<12} first5={got}");
        }
    }
    Ok(())
}
