use std::sync::mpsc::sync_channel;
use std::sync::{Arc, Mutex};
use std::thread;

fn main() {
    const PRODUCERS: usize = 3;
    const CONSUMERS: usize = 2;
    const BOUND: usize = 4; // capacite du canal borne

    // Canal borne : empeche les producteurs de prendre de l'avance infinie.
    let (tx, rx) = sync_channel::<i64>(BOUND);
    let rx = Arc::new(Mutex::new(rx));

    // --- Consommateurs (2) : chacun accumule une somme partielle ---
    let mut consumer_handles = Vec::new();
    for id in 0..CONSUMERS {
        let rx = Arc::clone(&rx);
        consumer_handles.push(thread::spawn(move || {
            let mut partial: i64 = 0;
            loop {
                // On verrouille le temps du recv, puis on relache.
                let msg = {
                    let guard = rx.lock().unwrap();
                    guard.recv()
                };
                match msg {
                    Ok(v) => partial += v,
                    Err(_) => break, // tous les senders sont droppes -> fin
                }
            }
            (id, partial)
        }));
    }

    // --- Producteurs (3) : chacun envoie 0..=99 (plusieurs messages) ---
    let mut producer_handles = Vec::new();
    for _ in 0..PRODUCERS {
        let tx = tx.clone();
        producer_handles.push(thread::spawn(move || {
            for v in 0..=99i64 {
                // send() bloque si le canal est plein -> contre-pression.
                tx.send(v).unwrap();
            }
            // `tx` est droppe ici : ce clone de sender disparait.
        }));
    }
    // On droppe le sender d'origine : il ne reste que ceux des threads.
    drop(tx);

    for h in producer_handles {
        h.join().unwrap();
    }

    let total: i64 = consumer_handles
        .into_iter()
        .map(|h| h.join().unwrap().1)
        .sum();

    let expected: i64 = (0..=99i64).sum::<i64>() * PRODUCERS as i64;
    println!("Somme calculee = {total}");
    println!("Somme attendue  = {expected}");
    assert_eq!(total, expected, "la somme ne correspond pas");
    println!("OK: la somme est correcte.");
}
