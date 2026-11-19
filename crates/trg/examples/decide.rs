use trg::{Actuator, Claim, Governor, Observation, Quantity};

fn main() {
    let mut governor = Governor::new([Actuator::new("worker", "cpu", 1.0, 0.0)]);
    let claims = [Claim::named("later").future_saving(4.0).on("worker")];

    let absent = governor.decide(&[Observation::of("cpu", Quantity::absent())], &claims, &[]);
    println!("absent");
    for (actuator, effort) in &absent.efforts {
        println!("  effort {actuator} {effort}");
    }

    let measured = governor.decide(&[Observation::measured("cpu", 0.0)], &claims, &[]);
    println!("measured");
    println!("{}", measured.explain("worker", "cpu"));
}
