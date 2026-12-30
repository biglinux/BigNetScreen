# BigNetScreen

Leve a tela do Linux para uma TV, um projetor ou um navegador na mesma rede.

![Janela principal do BigNetScreen listando dois receptores encontrados por perto, com compartilhamento por navegador e NDI abaixo](docs/screenshots/main-window.png)

[English](README.md)

- Espelhe a tela inteira, uma janela ou uma tela extra num Chromecast, numa televisão Miracast ou DLNA, ou em qualquer navegador.
- Envie vídeos, músicas e fotos para um Chromecast ou uma televisão Miracast ou DLNA e controle a reprodução pela janela.
- Continue compartilhando depois de fechar a janela: um serviço em segundo plano mantém a transmissão até você parar, e o computador não suspende sozinho enquanto isso, se a área de trabalho permitir.
- Publique a tela por NDI para o OBS e outros programas de produção.

## Instalar

No BigLinux e em outras distribuições que o empacotam:

```sh
sudo pacman -S bignetscreen
```

Nas demais, [instale a partir do código](docs/development.md#install-from-source). O NDI precisa do runtime proprietário do NDI, instalado à parte; a [configuração do NDI](docs/ndi.md) explica como.

## Usar

1. Abra o **BigNetScreen** e ponha o receptor no modo Cast ou de espelhamento de tela.
2. Em **Compartilhar**, escolha a tela inteira, uma janela, uma tela extra ou arquivos. Depois pressione **Compartilhar** no receptor e aprove o diálogo de captura da área de trabalho, se ele abrir.
3. Para um navegador, abra no aparelho que vai assistir o endereço ou o QR code que a janela mostra e digite o PIN.
4. Pressione **Parar compartilhamento** antes de trocar de receptor. Fechar a janela não para o compartilhamento.

Para um primeiro teste, use uma rede doméstica ou de escritório privada e um receptor perto do roteador. Isolamento de rede de convidados, rotas de VPN e regras de firewall podem esconder receptores ou bloquear a conexão de volta; a [solução de problemas](SUPPORT.md) ajuda a distinguir esses casos. O [bignetscreenctl](docs/command-line.md) faz o mesmo pelo terminal ou por um atalho de teclado, e outros programas podem usar a [interface D-Bus](docs/dbus-api.md).

## Recursos

| Receptor | O que é necessário | O que esperar |
| --- | --- | --- |
| Chromecast / Google Cast | Computador e receptor na mesma rede confiável | Espelhamento com pouco atraso quando o receptor permite; senão, uma transmissão HTTP com buffer. Também arquivos e músicas. |
| Miracast / Wi-Fi Display | Placa Wi-Fi e receptor com Wi-Fi Direct | Um enlace sem fio direto pelo NetworkManager. Também arquivos e músicas. |
| Miracast pela rede local | Computador e receptor na mesma rede confiável, com ou sem fio | A mesma imagem sem o enlace Wi-Fi Direct, nos receptores que oferecem esse modo (MS-MICE, da Microsoft). Também arquivos e músicas. |
| Televisão DLNA | Computador e televisão na mesma rede confiável | O reprodutor da televisão mostra uma transmissão ao vivo com alguns segundos de buffer. Também arquivos e músicas. |
| Navegador | Os plugins WebRTC e libnice do GStreamer neste computador | Uma página local e um PIN; nada a instalar em quem assiste. |
| Receptor NDI | O runtime do NDI | Publicação para programas de produção; nada mais depende do NDI. |

A codificação H.264 por hardware é usada quando o driver consegue produzir quadros; a codificação por software continua disponível. Tamanho da imagem, taxa de quadros e atraso dependem da origem, do receptor, do codificador e da rede. O [arquivo de configurações](docs/configuration.md) lista todas as preferências.

### Limites

- Receptores AirPlay aparecem na lista, mas não dá para compartilhar com eles.
- Um Chromecast é lembrado pela chave de dispositivo que prova na primeira vez; essa primeira conexão não é conferida com a autoridade certificadora do Google.
- A página do navegador, o PIN, as transmissões HTTP e o Miracast pela rede local não são criptografados. Compartilhe só em redes confiáveis e nunca exponha essas portas à Internet; o [modelo de segurança](SECURITY.md) traz os detalhes.

## Ajuda

Relate um problema, ou um receptor que funciona ou falha, no [rastreador de issues](https://github.com/biglinux/BigNetScreen/issues), seguindo o [SUPPORT.md](SUPPORT.md) para saber o que incluir. Notas dos protocolos estão em [docs](docs/).

## Contribuir

A [arquitetura](ARCHITECTURE.md) mapeia os crates, e o [guia de contribuição](CONTRIBUTING.md) explica como compilar, testar e enviar uma mudança focada. O que torna uma versão estável está na [seção de releases](CONTRIBUTING.md#releasing).

## Licença

[GPL-3.0-or-later](COPYING). O plugin NDI do GStreamer incluído mantém sua licença MPL-2.0 e patches documentados; o runtime proprietário do NDI não está incluído. Cast, Miracast, DLNA e NDI nomeiam alvos de interoperabilidade, não afiliação ou certificação.
