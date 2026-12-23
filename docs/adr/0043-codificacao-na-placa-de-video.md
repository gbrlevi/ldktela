# ADR-0043 — Captura e H.264 na placa de vídeo, com o VP9 de reserva

- **Status:** Proposto — em teste no canary. Vira Aceito ou Rejeitado com a medição descrita no fim.
- **Data:** 2026-12-22
- **Se aceito, substitui em parte:** [ADR-0032](0032-a-escada-do-vp9-e-temporal.md) (que passa a
  valer só para o caminho de reserva)
- **Refina:** [ADR-0026](0026-publicacao-no-rust-nativo.md)

## Contexto

Transmitir um jogo custa ao jogo. O encode VP9 leva cerca de 1,3 núcleo a 1080p60 (ADR-0032), e antes
dele cada quadro é copiado da placa para a memória, convertido e reduzido no processador. Programas
como o Parsec não pagam nada disso: o quadro nasce, é convertido e é codificado dentro da placa.

O ADR-0032 registrou que não há encoder de hardware neste build, e continua verdade: o SDK do LiveKit
não o compila para Windows. Mas o mesmo SDK aceita vídeo **já codificado** (`PreEncoded`) e devolve o
que um encoder externo precisa para se comportar: o bitrate alvo do controle de congestionamento e os
pedidos de quadro-chave.

## Decisão

1. **Um segundo caminho de publicação da tela, inteiro na GPU** (`desktop/src-tauri/src/gpu/`):
   Windows.Graphics.Capture → `ID3D11VideoProcessor` (cor e escala) → encoder H.264 do Media
   Foundation → LiveKit. O Media Foundation é a interface comum a NVIDIA, AMD e Intel; não há código
   por fabricante. O que chega à memória é o vídeo pronto.
2. **O VP9 por software fica, intacto, e é a reserva.** A escolha é feita **antes** de publicar,
   porque o codec faz parte da publicação, e é feita codificando de verdade: abre a placa, codifica
   quadros em branco e exige de volta um quadro-chave pedido no meio. Qualquer falha leva ao VP9, com
   o motivo na tela.
3. **Falha no meio encerra a transmissão, dizendo por quê**, e a próxima da mesma sessão vai de VP9.
   Trocar de codec com a trilha no ar seria despublicar e publicar de novo por baixo de quem assiste;
   não se paga essa complexidade antes de saber se acontece.
4. **O seletor deixa desligar.** É como se compara um caminho com o outro na mesma máquina.
5. **A placa preferida é a dona do monitor.** Num notebook com duas, isso costuma pôr o trabalho na
   integrada e deixar a do jogo em paz.
6. **Só a tela.** A câmera continua em VP9 por software: 720p30 é barato.

## Consequências

**Fica fácil:** transmitir sem disputar núcleo com o jogo.

**Fica caro:** H.264 precisa de mais bitrate que o VP9 para a mesma imagem, e o teto é o mesmo. Em
texto parado o VP9 tende a ficar melhor.

**Fica perdido, neste caminho:** a escada temporal do ADR-0032. Há uma camada só, então quem tem rede
ruim não cai para 30 ou 15 fps: a transmissão inteira se adapta ao que o publicador consegue subir, e
o espectador que não acompanha perde quadro.

**Fica visível no Windows 10:** a borda amarela que o sistema desenha em volta do que é capturado.
Quem assiste não a vê. No Windows 11 ela é desligada.

## Alternativas rejeitadas

**NVENC direto, e AMF e QuickSync ao lado.** Três SDKs, três conjuntos de defeitos. O Media Foundation
cobre os três com o que o Windows já tem instalado.

**Compilar o libwebrtc com encoders de hardware.** Horas de compilação e um fork para manter, e a
captura ainda copiaria cada quadro para a memória.

**HEVC ou AV1.** Comprimem melhor, mas dependem de placa nova dos dois lados. H.264 todo WebView2
decodifica.

## O que decide

Um jogo de verdade, na mesma cena, com alguém assistindo, em três rodadas: sem transmitir, com a placa
de vídeo e com ela desligada no seletor. Aceita-se se a queda de fps com a placa for claramente menor
do que com o VP9 e a imagem de quem assiste não for pior a ponto de incomodar.

**Nada disto foi medido ainda.** O protótipo foi escrito sem acesso a uma máquina com encoder de
hardware: o CI só prova que compila e que uma máquina sem encoder cai no VP9.
