{ ---------------------------------------------------------------------------
  Camada visual do instalador casSQL no estilo Windows 11 (Fluent, minimalista).

  Injetado por #include DENTRO da secao [Code] de cassql.iss, portanto contem
  apenas Pascal Script: sem cabecalho de secao e sem comentarios com ';'.

  Mantem o mesmo LAYOUT da versao anterior (faixa no topo, barra lateral de
  etapas a esquerda, cartao de conteudo a direita, botoes no pe) e troca so a
  linguagem visual:

    - superficies claras em vez de azul saturado
    - sem relevo 3D: bordas de 1 px e cantos retos
    - azul de acento #0067C0 apenas em foco, acento e estado ativo
    - marcadores de etapa (numero, circulo cheio, visto) em vez de icones 16x16
    - Segoe UI Variable, hierarquia por tamanho e peso, nao por cor forte
  --------------------------------------------------------------------------- }

const
  { $00BBGGRR }
  UI_WINDOW   = $00F3F3F3;
  UI_SIDEBAR  = $00FAFAFA;
  UI_CARD     = $00FFFFFF;
  UI_DIVIDER  = $00E5E5E5;
  UI_ACCENT   = $00C06700;  { #0067C0 }
  UI_TEXT     = $001A1A1A;
  UI_TEXT_SEC = $00616161;
  UI_TEXT_MUTE= $008A8A8A;

  UI_WINDOW_W  = 940;
  UI_WINDOW_H  = 660;
  UI_SIDEBAR_W = 268;
  UI_HEADER_H  = 56;
  UI_FOOTER_H  = 72;
  UI_STEPS     = 6;

  { Margem interna do cartao de conteudo. }
  UI_PAD = 28;

var
  UiWindowBg: TBitmapImage;
  UiSidebarBg: TBitmapImage;
  UiHeaderDivider: TBitmapImage;
  UiFooterDivider: TBitmapImage;
  UiSidebarDivider: TBitmapImage;
  UiSidebarRule: TBitmapImage;
  UiLogo: TBitmapImage;
  UiWordmark: TBitmapImage;
  UiHero: TBitmapImage;
  UiStepMark: array[1..UI_STEPS] of TBitmapImage;
  UiStepTitle: array[1..UI_STEPS] of TLabel;
  UiStepState: array[1..UI_STEPS] of Integer;  { 0 pendente, 1 ativa, 2 concluida }
  UiHint: TLabel;
  UiCard: TPanel;
  UiCardTitle: TLabel;
  UiCardSub: TLabel;
  UiActiveStep: Integer;

{ Texto no idioma escolhido no inicio do instalador. }
function Tx(const Pt, En: String): String;
begin
  if ActiveLanguage = 'english' then Result := En else Result := Pt;
end;

{ Titulo curto de cada etapa. Uma linha: no Fluent a lista respira. }
function UiStepText(Index: Integer): String;
begin
  case Index of
    1: Result := Tx('Boas-vindas', 'Welcome');
    2: Result := Tx('Licença', 'License');
    3: Result := Tx('Local de instalação', 'Install location');
    4: Result := Tx('Componentes', 'Components');
    5: Result := Tx('Senha e rede', 'Password and network');
    6: Result := Tx('Concluir', 'Finish');
  else
    Result := '';
  end;
end;

function UiLoadBitmap(AParent: TWinControl; const FileName: String;
  ALeft, ATop, AWidth, AHeight: Integer): TBitmapImage;
var
  img: TBitmapImage;
  path: String;
begin
  img := TBitmapImage.Create(AParent);
  img.Parent := AParent;
  img.SetBounds(ALeft, ATop, AWidth, AHeight);
  img.Stretch := True;
  path := ExpandConstant('{tmp}\') + FileName;
  if FileExists(path) then
    img.Bitmap.LoadFromFile(path)
  else
    Log('casSQL UI: bitmap ausente: ' + path);
  Result := img;
end;

{ Conta linhas de um texto com quebras explicitas. }
function UiCountLines(const S: String): Integer;
var
  i: Integer;
begin
  Result := 1;
  for i := 1 to Length(S) do
    if S[i] = #10 then Result := Result + 1;
end;

{ Rotulo com bounds FIXOS. AutoSize fazia os rotulos da barra lateral perderem
  posicao quando o Inno chamava AdjustHeight nos rotulos das paginas. }
function UiLabel(AParent: TWinControl; ALeft, ATop, AWidth: Integer;
  ASize: Integer; AColor: Longint; ABold: Boolean;
  const ACaption: String): TLabel;
var
  l: TLabel;
  lineH: Integer;
begin
  l := TLabel.Create(AParent);
  l.Parent := AParent;
  l.AutoSize := False;
  l.Transparent := True;
  l.WordWrap := True;
  l.Font.Name := 'Segoe UI';
  l.Font.Size := ASize;
  l.Font.Color := AColor;
  if ABold then l.Font.Style := [fsBold] else l.Font.Style := [];
  l.Caption := ACaption;
  { 1,7x o corpo cobre acento e descendente (o "Q" de casSQL). }
  lineH := ScaleY((ASize * 17) div 10);
  l.SetBounds(ALeft, ATop, AWidth, lineH * UiCountLines(ACaption) + ScaleY(2));
  Result := l;
end;

{ Linha divisoria de 1 px. }
function UiRule(AParent: TWinControl; ALeft, ATop, AWidth: Integer): TBitmapImage;
begin
  Result := UiLoadBitmap(AParent, 'divider.bmp', ALeft, ATop, AWidth, ScaleY(1));
end;

{ Remove o tema do controle (usado onde o relevo nativo atrapalha). }
procedure UiFlatten(C: TWinControl);
begin
  if C <> nil then SetWindowTheme(C.Handle, ' ', ' ');
end;

{ Botao no estilo Fluent: fonte Segoe UI, altura confortavel. O Inno usa
  TNewButton nativo, entao o tema do Windows 11 ja arredonda os cantos; so o
  tamanho e a tipografia precisam de ajuste. }
procedure UiStyleButton(Btn: TNewButton; Primary: Boolean);
begin
  if Btn = nil then exit;
  Btn.Font.Name := 'Segoe UI';
  Btn.Font.Size := 9;
  if Primary then
  begin
    Btn.Font.Style := [fsBold];
    Btn.Default := True;
  end
  else
    Btn.Font.Style := [];
end;

{ Faixa do topo: fundo claro, logo a esquerda, divisor de 1 px no pe. }
procedure UiBuildHeader();
begin
  UiWindowBg := UiLoadBitmap(WizardForm, 'bar.bmp',
    0, 0, WizardForm.ClientWidth, WizardForm.ClientHeight);

  UiLogo := UiLoadBitmap(WizardForm, 'logo.bmp',
    ScaleX(UI_PAD), ScaleY(0), ScaleX(420), ScaleY(UI_HEADER_H));

  UiHeaderDivider := UiRule(WizardForm, 0, ScaleY(UI_HEADER_H),
    WizardForm.ClientWidth);
end;

{ Barra lateral: lista de etapas com marcador, divisor e dica contextual. }
procedure UiBuildSidebar();
var
  i, y, markX, textX, textW: Integer;
begin
  UiSidebarBg := UiLoadBitmap(WizardForm, 'sidebar.bmp',
    0, ScaleY(UI_HEADER_H + 1), ScaleX(UI_SIDEBAR_W),
    WizardForm.ClientHeight - ScaleY(UI_HEADER_H + 1));

  UiSidebarDivider := UiLoadBitmap(WizardForm, 'divider.bmp',
    ScaleX(UI_SIDEBAR_W), ScaleY(UI_HEADER_H + 1), ScaleX(1),
    WizardForm.ClientHeight - ScaleY(UI_HEADER_H + 1));

  markX := ScaleX(UI_PAD);
  textX := ScaleX(UI_PAD + 32);
  textW := ScaleX(UI_SIDEBAR_W) - textX - ScaleX(16);

  y := ScaleY(UI_HEADER_H + 28);
  for i := 1 to UI_STEPS do
  begin
    UiStepMark[i] := UiLoadBitmap(WizardForm, 'step-' + IntToStr(i) + '-pending.bmp',
      markX, y, ScaleX(20), ScaleY(20));
    UiStepTitle[i] := UiLabel(WizardForm, textX, y + ScaleY(2), textW, 9,
      UI_TEXT_SEC, False, UiStepText(i));
    UiStepState[i] := 0;
    y := y + ScaleY(40);
  end;

  y := y + ScaleY(8);
  UiSidebarRule := UiRule(WizardForm, ScaleX(UI_PAD), y,
    ScaleX(UI_SIDEBAR_W) - ScaleX(UI_PAD * 2));
  y := y + ScaleY(20);

  UiHint := UiLabel(WizardForm, ScaleX(UI_PAD), y,
    ScaleX(UI_SIDEBAR_W) - ScaleX(UI_PAD * 2), 9, UI_TEXT_MUTE, False, '');
  UiHint.Height := ScaleY(110);

  UiWordmark := UiLoadBitmap(WizardForm, 'wordmark.bmp',
    ScaleX(UI_PAD), WizardForm.ClientHeight - ScaleY(48),
    ScaleX(120), ScaleY(24));
end;

{ Cartao branco de conteudo, com titulo, subtitulo e area para a pagina. }
procedure UiBuildCard();
var
  cardLeft, cardTop, cardW, cardH: Integer;
begin
  cardLeft := ScaleX(UI_SIDEBAR_W + 1);
  cardTop := ScaleY(UI_HEADER_H + 1);
  cardW := WizardForm.ClientWidth - cardLeft;
  cardH := WizardForm.ClientHeight - cardTop - ScaleY(UI_FOOTER_H);

  UiCard := TPanel.Create(WizardForm);
  UiCard.Parent := WizardForm;
  UiCard.SetBounds(cardLeft, cardTop, cardW, cardH);
  UiCard.BevelOuter := bvNone;
  UiCard.Color := UI_CARD;
  UiCard.ParentBackground := False;

  UiLoadBitmap(UiCard, 'card.bmp', 0, 0, cardW, cardH);

  UiCardTitle := UiLabel(UiCard, ScaleX(UI_PAD), ScaleY(UI_PAD),
    cardW - ScaleX(UI_PAD * 2), 16, UI_TEXT, True, '');
  UiCardSub := UiLabel(UiCard, ScaleX(UI_PAD),
    ScaleY(UI_PAD) + ScaleY(30), cardW - ScaleX(UI_PAD * 2), 9,
    UI_TEXT_SEC, False, '');

  UiFooterDivider := UiRule(WizardForm, cardLeft,
    cardTop + cardH, cardW);
end;

{ Cada pagina do notebook tem tamanho fixo herdado do formulario original
  (596x432). Sem redimensionar as paginas, e nao apenas o notebook, o conteudo
  cai fora da area visivel e a pagina aparece vazia. }
procedure UiResizePage(P: TNewNotebookPage; W, H: Integer);
begin
  if P = nil then exit;
  P.SetBounds(0, 0, W, H);
  P.Color := UI_CARD;
end;

procedure UiWiden(C: TControl; W: Integer);
begin
  if C <> nil then C.Width := W;
end;

procedure UiResizePages(W, H: Integer);
var
  contentW: Integer;
begin
  UiResizePage(WizardForm.WelcomePage, W, H);
  UiResizePage(WizardForm.InnerPage, W, H);
  UiResizePage(WizardForm.FinishedPage, W, H);

  WizardForm.InnerNotebook.SetBounds(0, 0, W, H);

  UiResizePage(WizardForm.LicensePage, W, H);
  UiResizePage(WizardForm.PasswordPage, W, H);
  UiResizePage(WizardForm.InfoBeforePage, W, H);
  UiResizePage(WizardForm.UserInfoPage, W, H);
  UiResizePage(WizardForm.SelectDirPage, W, H);
  UiResizePage(WizardForm.SelectComponentsPage, W, H);
  UiResizePage(WizardForm.InfoAfterPage, W, H);
  UiResizePage(WizardForm.SelectProgramGroupPage, W, H);
  UiResizePage(WizardForm.SelectTasksPage, W, H);
  UiResizePage(WizardForm.ReadyPage, W, H);
  UiResizePage(WizardForm.PreparingPage, W, H);
  UiResizePage(WizardForm.InstallingPage, W, H);

  contentW := W;

  { Boas-vindas e conclusao: no estilo classico o texto comeca depois de uma
    imagem lateral de 164 px, que aqui esta oculta. Sem reposicionar, o texto
    corre para fora da borda direita. }
  WizardForm.WelcomeLabel1.Visible := False;
  WizardForm.WelcomeLabel2.SetBounds(0, 0, contentW, H);
  WizardForm.WelcomeLabel2.WordWrap := True;
  WizardForm.FinishedHeadingLabel.Visible := False;
  WizardForm.FinishedLabel.SetBounds(0, 0, contentW, H);
  WizardForm.FinishedLabel.WordWrap := True;

  { Licenca: texto, memo e os radios empilhados, todos dentro da area visivel. }
  WizardForm.LicenseLabel1.SetBounds(0, 0, contentW, ScaleY(18));
  WizardForm.LicenseLabel1.WordWrap := True;
  WizardForm.LicenseLabel1.AdjustHeight;

  WizardForm.LicenseMemo.SetBounds(0,
    WizardForm.LicenseLabel1.Height + ScaleY(12),
    contentW, H - WizardForm.LicenseLabel1.Height - ScaleY(78));
  UiFlatten(WizardForm.LicenseMemo);

  WizardForm.LicenseAcceptedRadio.SetBounds(0,
    WizardForm.LicenseMemo.Top + WizardForm.LicenseMemo.Height + ScaleY(14),
    contentW, ScaleY(22));
  WizardForm.LicenseNotAcceptedRadio.SetBounds(0,
    WizardForm.LicenseAcceptedRadio.Top + ScaleY(26), contentW, ScaleY(22));

  { Local de instalacao. }
  { O icone de pasta do estilo classico fica espremido numa faixa fina acima do
    campo quando o rotulo e reposicionado; no Fluent ele nao e necessario. }
  WizardForm.SelectDirBitmapImage.Visible := False;
  WizardForm.SelectDirLabel.SetBounds(0, 0, contentW, ScaleY(18));
  WizardForm.SelectDirLabel.WordWrap := True;
  WizardForm.SelectDirLabel.AdjustHeight;
  WizardForm.SelectDirBrowseLabel.Visible := False;

  WizardForm.DirEdit.SetBounds(0,
    WizardForm.SelectDirLabel.Height + ScaleY(18),
    contentW - ScaleX(118), ScaleY(28));
  WizardForm.DirBrowseButton.SetBounds(
    WizardForm.DirEdit.Left + WizardForm.DirEdit.Width + ScaleX(10),
    WizardForm.DirEdit.Top - ScaleY(1), ScaleX(106), ScaleY(30));
  UiStyleButton(WizardForm.DirBrowseButton, False);

  WizardForm.DiskSpaceLabel.SetBounds(0,
    WizardForm.DirEdit.Top + WizardForm.DirEdit.Height + ScaleY(16),
    contentW, ScaleY(18));
  WizardForm.DiskSpaceLabel.AdjustHeight;

  { Componentes e tarefas. }
  WizardForm.SelectComponentsLabel.SetBounds(0, 0, contentW, ScaleY(18));
  WizardForm.SelectComponentsLabel.WordWrap := True;
  WizardForm.SelectComponentsLabel.AdjustHeight;
  { A caixa de tipo (Completa / Somente ferramentas / Personalizada) fica entre o
    rotulo e a lista. Sem posiciona-la, ela cobria o primeiro componente. }
  WizardForm.TypesCombo.SetBounds(0,
    WizardForm.SelectComponentsLabel.Height + ScaleY(14), contentW, ScaleY(24));
  WizardForm.TypesCombo.Font.Name := 'Segoe UI';
  WizardForm.TypesCombo.Font.Size := 9;
  WizardForm.ComponentsList.SetBounds(0,
    WizardForm.TypesCombo.Top + WizardForm.TypesCombo.Height + ScaleY(10),
    contentW,
    H - WizardForm.TypesCombo.Top - WizardForm.TypesCombo.Height - ScaleY(48));
  UiFlatten(WizardForm.ComponentsList);
  WizardForm.ComponentsDiskSpaceLabel.SetBounds(0,
    WizardForm.ComponentsList.Top + WizardForm.ComponentsList.Height + ScaleY(12),
    contentW, ScaleY(18));

  WizardForm.SelectTasksLabel.SetBounds(0, 0, contentW, ScaleY(18));
  WizardForm.SelectTasksLabel.WordWrap := True;
  WizardForm.SelectTasksLabel.AdjustHeight;
  WizardForm.TasksList.SetBounds(0,
    WizardForm.SelectTasksLabel.Height + ScaleY(16),
    contentW, H - WizardForm.SelectTasksLabel.Height - ScaleY(26));
  UiFlatten(WizardForm.TasksList);

  { Pronto para instalar. }
  WizardForm.ReadyLabel.SetBounds(0, 0, contentW, ScaleY(18));
  WizardForm.ReadyLabel.WordWrap := True;
  WizardForm.ReadyLabel.AdjustHeight;
  WizardForm.ReadyMemo.SetBounds(0,
    WizardForm.ReadyLabel.Height + ScaleY(16),
    contentW, H - WizardForm.ReadyLabel.Height - ScaleY(26));
  UiFlatten(WizardForm.ReadyMemo);

  { Instalando. }
  WizardForm.StatusLabel.SetBounds(0, 0, contentW, ScaleY(18));
  WizardForm.ProgressGauge.SetBounds(0, ScaleY(30), contentW, ScaleY(6));
  WizardForm.FilenameLabel.SetBounds(0, ScaleY(46), contentW, ScaleY(18));
end;

{ Paginas criadas com CreateInputQueryPage (senha, rede) dimensionam campos e
  rotulos pela largura original da superficie (~417 px). Com o cartao mais largo
  eles ficavam curtos e desalinhados do resto do conteudo.
  No Pascal Script `Edits` e uma propriedade indexada sem `Count`, por isso a
  quantidade de campos vem no parametro. }
procedure UiFitInputPage(Page: TInputQueryWizardPage; FieldCount: Integer);
var
  i, w: Integer;
begin
  if Page = nil then exit;
  w := Page.SurfaceWidth;
  Page.SubCaptionLabel.Width := w;
  Page.SubCaptionLabel.Font.Name := 'Segoe UI';
  Page.SubCaptionLabel.Font.Color := UI_TEXT_SEC;
  Page.SubCaptionLabel.AdjustHeight;
  for i := 0 to FieldCount - 1 do
  begin
    Page.PromptLabels[i].Width := w;
    Page.PromptLabels[i].Font.Name := 'Segoe UI';
    Page.PromptLabels[i].Font.Color := UI_TEXT;
    Page.Edits[i].Width := w;
    Page.Edits[i].Font.Name := 'Segoe UI';
    Page.Edits[i].Font.Size := 9;
  end;
end;

{ Tipografia Fluent em todos os textos do assistente: Segoe UI, cinza-escuro,
  hierarquia por tamanho. O estilo classico do Inno usa corpo 8 e cores fortes. }
procedure UiStyleText(L: TNewStaticText; ASize: Integer; AColor: Longint);
begin
  if L = nil then exit;
  L.Font.Name := 'Segoe UI';
  L.Font.Size := ASize;
  L.Font.Color := AColor;
  L.Font.Style := [];
end;

procedure UiStyleWizardText();
begin
  UiStyleText(WizardForm.WelcomeLabel2, 10, UI_TEXT_SEC);
  UiStyleText(WizardForm.FinishedLabel, 10, UI_TEXT_SEC);
  UiStyleText(WizardForm.LicenseLabel1, 9, UI_TEXT_SEC);
  UiStyleText(WizardForm.SelectDirLabel, 9, UI_TEXT_SEC);
  UiStyleText(WizardForm.DiskSpaceLabel, 8, UI_TEXT_MUTE);
  UiStyleText(WizardForm.SelectComponentsLabel, 9, UI_TEXT_SEC);
  UiStyleText(WizardForm.ComponentsDiskSpaceLabel, 8, UI_TEXT_MUTE);
  UiStyleText(WizardForm.SelectTasksLabel, 9, UI_TEXT_SEC);
  UiStyleText(WizardForm.ReadyLabel, 9, UI_TEXT_SEC);
  UiStyleText(WizardForm.StatusLabel, 9, UI_TEXT_SEC);
  UiStyleText(WizardForm.FilenameLabel, 8, UI_TEXT_MUTE);

  WizardForm.DirEdit.Font.Name := 'Segoe UI';
  WizardForm.DirEdit.Font.Size := 9;
  WizardForm.ComponentsList.Font.Name := 'Segoe UI';
  WizardForm.ComponentsList.Font.Size := 9;
  WizardForm.TasksList.Font.Name := 'Segoe UI';
  WizardForm.TasksList.Font.Size := 9;
  WizardForm.ReadyMemo.Font.Name := 'Consolas';
  WizardForm.ReadyMemo.Font.Size := 9;
  WizardForm.LicenseMemo.Font.Name := 'Segoe UI';
  WizardForm.LicenseMemo.Font.Size := 9;
  WizardForm.LicenseAcceptedRadio.Font.Name := 'Segoe UI';
  WizardForm.LicenseAcceptedRadio.Font.Size := 9;
  WizardForm.LicenseNotAcceptedRadio.Font.Name := 'Segoe UI';
  WizardForm.LicenseNotAcceptedRadio.Font.Size := 9;
  WizardForm.RunList.Font.Name := 'Segoe UI';
  WizardForm.RunList.Font.Size := 9;
end;

{ Pagina final: o Inno posiciona a lista "Abrir ..." a direita da imagem lateral
  (oculta) e logo abaixo do texto padrao. Chamado depois de trocar o texto, para
  a lista ficar na margem esquerda, colada ao texto novo. }
procedure UiLayoutFinished();
var
  y: Integer;
begin
  WizardForm.FinishedLabel.AdjustHeight;
  y := WizardForm.FinishedLabel.Top + WizardForm.FinishedLabel.Height + ScaleY(18);
  WizardForm.RunList.SetBounds(0, y, WizardForm.FinishedLabel.Width,
    WizardForm.FinishedPage.Height - y);
end;

{ Atualizacao: so tres etapas (Atualizacao, Atualizando, Concluir). As demais
  somem e a dica sobe para nao deixar um buraco na barra lateral. }
procedure UiUseUpgradeSteps();
var
  i, shift: Integer;
begin
  UiStepTitle[1].Caption := Tx('Atualização', 'Upgrade');
  UiStepTitle[2].Caption := Tx('Atualizando', 'Upgrading');
  UiStepTitle[3].Caption := Tx('Concluir', 'Finish');
  for i := 4 to UI_STEPS do
  begin
    UiStepMark[i].Visible := False;
    UiStepTitle[i].Visible := False;
  end;
  shift := ScaleY(40) * (UI_STEPS - 3);
  UiSidebarRule.Top := UiSidebarRule.Top - shift;
  UiHint.Top := UiHint.Top - shift;
end;

{ Reposiciona os controles do assistente dentro do cartao. }
procedure UiReparentWizard();
var
  innerLeft, innerTop, innerW, innerH, btnY, btnW, btnH, footerRight: Integer;
begin
  { O assistente padrao traz um painel de titulo branco e duas imagens laterais
    que nao cabem no cartao; o titulo passa a ser desenhado por UiCardTitle. }
  WizardForm.MainPanel.Visible := False;
  WizardForm.Bevel.Visible := False;
  WizardForm.WizardBitmapImage.Visible := False;
  { A pagina final tem a sua propria copia da imagem lateral, esticada para a
    altura da pagina: era o logo distorcido ao lado das opcoes "Abrir ...". }
  WizardForm.WizardBitmapImage2.Visible := False;
  WizardForm.WizardSmallBitmapImage.Visible := False;

  innerLeft := ScaleX(UI_PAD);
  innerTop := ScaleY(UI_PAD + 62);
  innerW := UiCard.Width - ScaleX(UI_PAD * 2);
  innerH := UiCard.Height - innerTop - ScaleY(UI_PAD);

  WizardForm.OuterNotebook.Parent := UiCard;
  WizardForm.OuterNotebook.SetBounds(innerLeft, innerTop, innerW, innerH);
  UiResizePages(innerW, innerH);

  btnW := ScaleX(118);
  btnH := ScaleY(34);
  btnY := WizardForm.ClientHeight - ScaleY(UI_FOOTER_H)
          + ((ScaleY(UI_FOOTER_H) - btnH) div 2);
  footerRight := WizardForm.ClientWidth - ScaleX(UI_PAD);

  { Ordem Fluent, da direita para a esquerda: acao primaria, depois secundarias. }
  WizardForm.NextButton.SetBounds(footerRight - btnW, btnY, btnW, btnH);
  WizardForm.CancelButton.SetBounds(footerRight - (btnW * 2) - ScaleX(10),
    btnY, btnW, btnH);
  WizardForm.BackButton.SetBounds(footerRight - (btnW * 3) - ScaleX(20),
    btnY, btnW, btnH);

  UiStyleButton(WizardForm.NextButton, True);
  UiStyleButton(WizardForm.BackButton, False);
  UiStyleButton(WizardForm.CancelButton, False);
end;

{ Atualiza o marcador e a cor de uma etapa. }
procedure UiSetStepState(Index, State: Integer);
var
  name: String;
  path: String;
begin
  if (Index < 1) or (Index > UI_STEPS) then exit;
  if UiStepState[Index] = State then exit;
  UiStepState[Index] := State;

  case State of
    1: name := 'active';
    2: name := 'done';
  else
    name := 'pending';
  end;

  path := ExpandConstant('{tmp}\') + 'step-' + IntToStr(Index) + '-' + name + '.bmp';
  if FileExists(path) then
    UiStepMark[Index].Bitmap.LoadFromFile(path);

  if State = 1 then
  begin
    UiStepTitle[Index].Font.Color := UI_TEXT;
    UiStepTitle[Index].Font.Style := [fsBold];
  end
  else if State = 2 then
  begin
    UiStepTitle[Index].Font.Color := UI_TEXT_SEC;
    UiStepTitle[Index].Font.Style := [];
  end
  else
  begin
    UiStepTitle[Index].Font.Color := UI_TEXT_MUTE;
    UiStepTitle[Index].Font.Style := [];
  end;
end;

{ Marca a etapa corrente; as anteriores viram concluidas, as seguintes pendentes. }
procedure UiHighlightStep(Index: Integer);
var
  i: Integer;
begin
  if UiActiveStep = Index then exit;
  for i := 1 to UI_STEPS do
  begin
    if i < Index then
      UiSetStepState(i, 2)
    else if i = Index then
      UiSetStepState(i, 1)
    else
      UiSetStepState(i, 0);
  end;
  UiActiveStep := Index;
end;

procedure UiSetHint(const Text: String);
begin
  if UiHint <> nil then UiHint.Caption := Text;
end;

{ Titulo e subtitulo do cartao, substituindo o cabecalho do assistente padrao. }
procedure UiSetCardHeader(const Title, Subtitle: String);
begin
  if UiCardTitle <> nil then UiCardTitle.Caption := Title;
  if UiCardSub <> nil then UiCardSub.Caption := Subtitle;
end;

{ Ponto de entrada, chamado no fim de InitializeWizard. }
procedure UiApplyTheme();
begin
  WizardForm.BorderStyle := bsSingle;
  WizardForm.ClientWidth := ScaleX(UI_WINDOW_W);
  WizardForm.ClientHeight := ScaleY(UI_WINDOW_H);
  WizardForm.Position := poScreenCenter;
  WizardForm.Color := UI_WINDOW;
  WizardForm.Font.Name := 'Segoe UI';
  WizardForm.Font.Size := 9;

  UiBuildHeader();
  UiBuildSidebar();
  UiBuildCard();
  UiReparentWizard();
  UiStyleWizardText();

  UiActiveStep := -1;
  UiHighlightStep(1);
end;
