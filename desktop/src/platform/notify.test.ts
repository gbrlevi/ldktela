import { describe, expect, it } from 'vitest';
import { shouldNotify, shouldToastShare } from './notify';

/**
 * RF-27. O interessante aqui é o silêncio: o aplicativo passa o dia na bandeja,
 * então a notificação é o único aviso de que alguém abriu uma tela — e é
 * exatamente por isso que ela não pode disparar à toa. Notificar quem está
 * olhando para a janela, ou avisar a própria pessoa sobre a própria tela, é o
 * tipo de ruído que ensina o usuário a desligar notificações.
 */
describe('quando avisar que uma tela abriu', () => {
  const eu = 'ana';
  const outra = 'bruno';

  it('avisa quando outra pessoa transmite e a janela está escondida', () => {
    expect(shouldNotify({ publisherId: outra, selfId: eu, windowFocused: false })).toBe(true);
  });

  it('cala quando a janela está em foco', () => {
    expect(shouldNotify({ publisherId: outra, selfId: eu, windowFocused: true })).toBe(false);
  });

  it('nunca avisa a própria pessoa sobre a própria tela', () => {
    expect(shouldNotify({ publisherId: eu, selfId: eu, windowFocused: false })).toBe(false);
  });

  it('avisa mesmo sem saber quem somos', () => {
    // Acontece na janela entre o gateway conectar e o READY chegar. Silenciar
    // por precaução perderia justamente o aviso que interessa.
    expect(shouldNotify({ publisherId: outra, selfId: undefined, windowFocused: false })).toBe(
      true,
    );
  });
});

/**
 * ADR-0041. Ninguém entra sozinho numa tela, então com a janela em foco é o
 * aviso dentro do aplicativo que diz que há uma para entrar.
 */
describe('quando avisar dentro do aplicativo que uma tela abriu', () => {
  const eu = 'ana';
  const outra = 'bruno';

  it('avisa quando outra pessoa começa a compartilhar a tela e a janela está em foco', () => {
    expect(
      shouldToastShare({ publisherId: outra, selfId: eu, windowFocused: true, source: 'screen' }),
    ).toBe(true);
  });

  it('cala com a janela escondida, onde quem avisa é a notificação do sistema', () => {
    expect(
      shouldToastShare({ publisherId: outra, selfId: eu, windowFocused: false, source: 'screen' }),
    ).toBe(false);
  });

  it('não avisa a própria pessoa sobre a própria tela', () => {
    expect(
      shouldToastShare({ publisherId: eu, selfId: eu, windowFocused: true, source: 'screen' }),
    ).toBe(false);
  });

  it('não avisa de câmera, que aparece sozinha no palco', () => {
    expect(
      shouldToastShare({ publisherId: outra, selfId: eu, windowFocused: true, source: 'camera' }),
    ).toBe(false);
  });
});
