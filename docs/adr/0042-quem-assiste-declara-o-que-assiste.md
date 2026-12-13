# ADR-0042 — Quem assiste declara o que assiste, num atributo do LiveKit

- **Status:** Aceito
- **Data:** 2026-12-13
- **Corrige a aproximação do** [ADR-0036](0036-assinar-uma-tela-e-escolha-de-quem-assiste.md)
  ("quem está vendo a sua tela" contava a sala de mídia inteira)

## Contexto

"Quem está vendo a sua tela" (issue #10) contava todos os espectadores conectados à sala de mídia.
O ADR-0036 já registrava isso como aproximação. Com o [ADR-0041](0041-entrar-numa-tela-e-um-gesto.md)
ninguém mais entra numa tela sozinho, e a aproximação virou mentira: quem transmite via "3
assistindo" com ninguém do outro lado.

O SFU sabe quem assina o quê, mas não conta isso a quem publica: não há evento de assinatura para
o publicador nem webhook por assinatura. Alguém precisa dizer.

Dois caminhos foram pesados:

- **Rota REST + evento novo no gateway**, com o servidor guardando por sala quem assiste o quê.
  Não mexe no token, mas cria estado novo no servidor, um evento novo, limpeza na saída da sala e
  um segundo lugar onde "quem está na sala" pode divergir do LiveKit.
- **Atributo do participante no LiveKit**, que o SFU já sincroniza para todos, entrega a quem
  chega depois e apaga quando a pessoa sai.

## Decisão

**Cada espectador declara, no atributo `watching` do próprio participante, as publicações em que
entrou** — ids de publicação (`<dono>:<fonte>`) separados por vírgula, em ordem estável. A
declaração é reenviada só quando muda: ao entrar ou sair de uma tela, quando uma publicação começa
ou termina, e ao conectar.

**O token de espectador passa a ter `canUpdateOwnMetadata`; o de publicação, não.** É a única
permissão nova, e ela não dá acesso a mídia, a outra sala nem a outro participante.

**Quem transmite conta a partir das declarações**, separando tela de câmera. A conexão de
publicação (`~pub`) nunca é contada.

## Consequências

- "N assistindo" e "Vendo você" passam a dizer quem entrou de fato. O aviso de "marcha lenta sem
  ninguém assistindo" (ADR-0030) também passa a aparecer quando deve.
- A contagem é **declarada, não verificada**: um cliente adulterado pode dizer que assiste o que não
  assiste, ou o contrário. É só exibição; nada de autorização, admissão ou custo depende dela, e a
  autorização continua inteira no servidor (ADR-0010).
- Com `canUpdateOwnMetadata` o espectador também pode trocar o próprio nome e metadados no LiveKit.
  O aplicativo não exibe nenhum dos dois: nome e avatar vêm da réplica do Discord. Se algum dia
  passar a exibir, este ADR precisa ser revisto.
- Clientes antigos não declaram nada e deixam de ser contados. Um servidor antigo, sem a permissão,
  recusa a declaração; o cliente registra um aviso e continua assistindo normalmente.
