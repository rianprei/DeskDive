//! Prova headless da frente 4 (TTS por sentença + barge-in), sem ninguém
//! falar e sem som: pipeline real Piper faber | paplay --volume=0.
//!
//!   cargo run --example frente4_prova
//!
//! Reply longo injetado em chunks no segmenter; eco simulado ignorado;
//! transcrição simulada "para aí" cala medindo o silêncio (ms) e provando
//! com pgrep que piper+paplay morreram (sem órfão) e a pendente não tocou.
//! Eco acústico real (caixa->mic->STT) só com o Rian falando.

use deskdive::tts_barge::{BargeAction, BargeInGate, SentenceSegmenter, SpeechQueue};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

fn pgrep(pattern: &str) -> Vec<String> {
    Command::new("pgrep")
        .args(["-a", "-f", pattern])
        .output()
        .map(|o| {
            String::from_utf8_lossy(&o.stdout)
                .lines()
                .filter(|l| !l.contains("frente4_prova"))
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn wait_until(mut f: impl FnMut() -> bool, timeout: Duration) -> bool {
    let start = Instant::now();
    while start.elapsed() < timeout {
        if f() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    f()
}

fn main() {
    let home = std::env::var("HOME").unwrap_or_default();
    let base = format!("{home}/.local/share/deskdive-tts");
    let bin =
        std::env::var("DESKDIVE_PIPER_BIN").unwrap_or_else(|_| format!("{base}/venv/bin/piper"));
    let voice = std::env::var("DESKDIVE_TTS_VOICE").unwrap_or_else(|_| "faber".into());
    let model = if voice.ends_with(".onnx") {
        voice.clone()
    } else {
        format!("{base}/voices/pt_BR-{voice}-medium.onnx")
    };
    assert!(
        std::path::Path::new(&bin).exists() && std::path::Path::new(&model).exists(),
        "piper/modelo ausente: {bin} {model}"
    );
    println!("piper={bin} modelo={model} (paplay --volume=0, sem som)");
    // Marca única no pgrep: nome do modelo + volume=0 (outras frentes
    // podem estar medindo Piper ao mesmo tempo).
    let marca = std::path::Path::new(&model)
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let padrao = format!("{marca}|volume=0");

    // Mesmo pipeline do builder de produção, + volume 0 p/ prova headless.
    let queue = SpeechQueue::spawn(Arc::new(move |_sentence: &str| {
        let mut cmd = Command::new("sh");
        cmd.args([
            "-c",
            "exec \"$0\" --model \"$1\" --output-raw | paplay --raw --rate=22050 --format=s16le --channels=1 --volume=0",
            &bin,
            &model,
        ]);
        cmd
    }));
    let gate = BargeInGate::new(queue.clone(), vec!["deskdive".into(), "oi deskdive".into()]);

    // Reply longo chegando em chunks (streaming): sentença sai antes do fim.
    let chunks = [
        "Oi Rian, agora eu falo por sentença e paro na hora quando você manda. ",
        "Esta segunda sentença é bem longa para dar tempo de interromper no meio dela sem pressa nenhuma. ",
        "E esta terceira nunca deve tocar depois do para.",
    ];
    let mut seg = SentenceSegmenter::new();
    let t0 = Instant::now();
    let mut sentencas = 0;
    for chunk in chunks {
        for sentence in seg.push(chunk) {
            sentencas += 1;
            println!(
                "[{:>6.0?}] enfileirando {sentencas}: {sentence}",
                t0.elapsed()
            );
            queue.speak(sentence);
        }
    }
    if let Some(rest) = seg.flush() {
        sentencas += 1;
        println!(
            "[{:>6.0?}] enfileirando {sentencas} (flush): {rest}",
            t0.elapsed()
        );
        queue.speak(rest);
    }
    assert_eq!(sentencas, 3);
    assert!(wait_until(|| queue.is_speaking(), Duration::from_secs(5)));
    println!("[{:>6.0?}] falando (is_speaking)", t0.elapsed());

    // Pipeline real no ar?
    std::thread::sleep(Duration::from_millis(800));
    let antes = pgrep(&padrao);
    println!("pgrep durante a fala: {antes:?}");
    assert!(!antes.is_empty(), "pipeline piper|paplay não subiu");

    // Eco simulado: mic ouvindo a própria sentença 1.
    let eco = gate.on_transcript("agora eu falo por sentença e paro na hora", Instant::now());
    println!("[{:>6.0?}] STT simulado (eco) -> {eco:?}", t0.elapsed());
    assert_eq!(eco, BargeAction::IgnoreEcho);
    assert!(queue.is_speaking(), "eco calou a voz");

    // Fala qualquer durante o TTS: ducking.
    let duck = gate.on_transcript("abre o navegador", Instant::now());
    println!(
        "[{:>6.0?}] STT simulado (fala qualquer) -> {duck:?}",
        t0.elapsed()
    );
    assert_eq!(duck, BargeAction::Ducked);
    assert!(queue.is_speaking());

    // Barge-in pt simulado: mede o silêncio.
    let t_stop = Instant::now();
    let acao = gate.on_transcript("para aí", Instant::now());
    println!(
        "[{:>6.0?}] STT simulado 'para aí' -> {acao:?}",
        t0.elapsed()
    );
    assert!(matches!(acao, BargeAction::Stopped(_)));
    let calou = wait_until(|| !queue.is_speaking(), Duration::from_secs(3));
    let silencio = t_stop.elapsed();
    println!("silêncio após 'para aí': {silencio:.0?} (is_speaking=false: {calou})");
    assert!(calou && silencio < Duration::from_secs(2));

    let mortos = wait_until(|| pgrep(&padrao).is_empty(), Duration::from_secs(3));
    println!(
        "pgrep após stop: {:?} (pipeline inteiro morto em {:.0?}: {mortos})",
        pgrep(&padrao),
        t_stop.elapsed()
    );
    assert!(mortos, "sobrou órfão piper/paplay");

    std::thread::sleep(Duration::from_millis(1200));
    assert!(
        !queue.is_speaking(),
        "sentença pendente tocou depois do stop"
    );
    assert!(pgrep(&padrao).is_empty());
    println!("pendentes descartadas: nenhuma sentença tocou após o stop");

    // Wake interrompe e entrega o resto; stop_from_ui (HUD) também cala.
    queue.speak("Outra sentença longa falando sem parar para testar o wake agora.");
    assert!(wait_until(|| queue.is_speaking(), Duration::from_secs(5)));
    std::thread::sleep(Duration::from_millis(500));
    let t_wake = Instant::now();
    let wake = gate.on_transcript("oi deskdive abre o navegador", Instant::now());
    println!("STT simulado wake -> {wake:?}");
    assert_eq!(
        wake,
        BargeAction::InterruptAndListen {
            rest: "abre o navegador".into()
        }
    );
    assert!(wait_until(|| !queue.is_speaking(), Duration::from_secs(3)));
    println!("silêncio após wake: {:.0?}", t_wake.elapsed());

    queue.speak("Sentença para o stop do HUD calar no meio da fala agora mesmo.");
    assert!(wait_until(|| queue.is_speaking(), Duration::from_secs(5)));
    std::thread::sleep(Duration::from_millis(500));
    let t_ui = Instant::now();
    assert!(gate.stop_from_ui());
    assert!(wait_until(|| !queue.is_speaking(), Duration::from_secs(3)));
    assert!(wait_until(
        || pgrep(&padrao).is_empty(),
        Duration::from_secs(3)
    ));
    println!("silêncio após stop_from_ui: {:.0?}", t_ui.elapsed());

    println!(
        "PROVA OK frente4: streaming por sentença, eco ignorado, ducking, 'para aí'/wake/stop_ui calam o pipeline inteiro sem órfão"
    );
}
