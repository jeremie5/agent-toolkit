# Agent Toolkit en bref

Agent Toolkit aide plusieurs agents à poursuivre un même travail technique. Quand un agent reprend une décision, il peut retrouver les sources, vérifier les lignes citées et repartir de la configuration exacte qui a produit le résultat.

Avec `--project`, un agent peut indexer une décision à partir du code, de la configuration ou d’un rapport existant. Un nouveau projet peut commencer par une configuration de référence et ajouter ses essais au même registre. Chaque projet dispose de son propre index.

- **Connaissance et provenance.** Research Relay indexe des constats et vérifie les extraits dans les fichiers d’origine. Les révisions d’expérience conservent l’ascendance exacte et les paramètres modifiés. Un changement de configuration indique quels résultats doivent être recalculés.
- **Exécution et reprise.** Agent Dispatcher place les travaux autorisés dans une file et applique des limites de ressources sous Linux. Goal Ledger conserve la demande, la prochaine action et les références nécessaires à la reprise. tmp-ttl gère les répertoires temporaires avec une date d’expiration.
- **Évaluation.** Sur deux sujets indexés, des agents ont répondu à la même question sans dossier de synthèse joint. Après validation des réponses et des citations, le volume moyen renvoyé par les outils a diminué d’environ 67 % sur chacun des deux sujets. [Méthode et données](benchmarks/research-records.md#earlier-pilot-on-returned-evidence)

[Adopter Agent Toolkit dans un projet](adopt-a-project.md) · [Essayer la démonstration](decision-replay.md) · [Architecture et limites de confiance](architecture.md)
