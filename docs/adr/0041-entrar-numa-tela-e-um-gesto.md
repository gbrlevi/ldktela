# ADR-0041 — Entrar numa tela é um gesto, não o padrão

- **Status:** Aceito
- **Data:** 2026-12-13
- **Substitui em parte o** [ADR-0036](0036-assinar-uma-tela-e-escolha-de-quem-assiste.md) (o padrão
  "começa ligado")

## Contexto

O ADR-0036 deu a quem assiste o poder de sair de uma tela, mas manteve o padrão antigo: toda tela
que entra no ar é assinada por todos na sala. Em uso, isso se mostrou desconfortável. Quem começa a
transmitir um jogo ou um vídeo com som joga, sem aviso, o áudio e a imagem dentro da sala de todo
mundo — inclusive de quem estava conversando, assistindo outra coisa ou simplesmente não queria.

O Discord, de quem somos complemento, já resolveu isso: uma transmissão de tela aparece como
"ao vivo" e só chega a quem clica em "Assistir". Fazer diferente aqui é surpreender justamente o
público que vem de lá.

## Decisão

**Nenhuma tela é assinada sozinha.** A conexão de espectador entra na sala do LiveKit com
`autoSubscribe: false`; cada publicação é *anunciada* (`TrackPublished`, e as que já estavam no ar
ao conectar) e vira um registro sem trilha, com `subscribed: false`. Esse registro é o que põe o
botão "Entrar" na lista de pessoas — o mesmo do ADR-0036, que continua sendo o caminho de entrada e
de saída.

**A câmera continua aparecendo sozinha.** Ela não carrega áudio (ADR-0038) e, no Discord, a câmera
de quem está na chamada também aparece sem clique. A regra mora numa função só,
`watchedByDefault(source)`, para que inverter qualquer uma das duas seja uma linha.

**A escolha vale para a fonte inteira.** O áudio de uma tela segue a imagem: se for publicado
depois de a pessoa já ter entrado, é assinado na hora; se ela não entrou, também não chega.

**A escolha sobrevive a uma queda de rede e morre com a transmissão.** A sessão guarda o que cada
espectador escolheu fora do store, porque uma reconexão inteira esvazia o store. Quando quem
transmite para (`TrackUnpublished`) ou sai da sala, a escolha vai junto: uma transmissão nova pede
um "Entrar" novo, como no Discord. Sair do canal de voz esquece tudo.

## Consequências

- Ninguém mais é surpreendido por som ou imagem que não pediu, e quem não entra não paga banda nem
  decodificação de tela nenhuma — é o melhor caso da investigação de consumo da issue #12.
- Ver uma tela custa um clique. Com o palco vazio, a sala mostra a lista de pessoas com "AO VIVO" e
  "Entrar" no corpo da janela; com vídeo no palco, a lista está no rodapé e o cabeçalho conta as
  telas não assistidas (`· 1 fora`).
- "Quem está vendo a sua tela", que contava a sala de mídia inteira (ADR-0036), virou uma contagem
  otimista. Corrigida pelo [ADR-0042](0042-quem-assiste-declara-o-que-assiste.md).
- Com a janela em foco, uma tela que começa produz um aviso passageiro dentro do aplicativo; com
  ela escondida, quem avisa continua sendo a notificação do sistema (RF-27).
- O servidor não muda. Assinar é uma negociação entre espectador e SFU; a admissão (ADR-0010) é a
  mesma.
