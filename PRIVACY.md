# Privacy Policy

Effective date: December 5, 2026

Pinterest Saves to Evernote is an open-source personal sync tool. It reads Pinterest data from the account you configure and creates Evernote notes in the Evernote account you configure.

## Data Accessed

When you run this tool, it may access:

- Pinterest account, board, and Pin metadata, including titles, descriptions, image URLs, source links, board names, author information, and save times.
- Pinterest images, when image attachment or Gemini image descriptions are enabled.
- Public Pinterest Pin comments, when comment scraping is enabled.
- Evernote account metadata needed to create notes and find the selected notebook.

## How Data Is Used

The sync uses this data to create one Evernote note per newly saved Pinterest Pin.

This project does not sell data, use data for advertising, or send data to any analytics service.

## Storage

This project does not operate a hosted server.

If you run it through GitHub Actions, credentials are stored in your own GitHub repository secrets, and sync state is stored in your own GitHub Actions cache or artifacts. The sync state contains processed Pin IDs and timestamps. With Gemini enabled, it also holds pending Pin metadata, including image URLs, and any generated descriptions and tags until the corresponding notes are created. People with access to the workflow artifacts can read this state.

Pinterest and Evernote tokens may also be stored locally if you run the tool on your own machine.

## Sharing

Data is sent only to services required for the sync:

- Pinterest, to read Pins and related metadata.
- Evernote, to create notes.
- Google, when you enable Gemini, to describe the image and suggest tags. The request contains the image and a fixed prompt. Depending on the terms that apply in your region, Google may use free-tier inputs and responses to improve its products, including through human review. [Gemini API terms for unpaid services](https://aistudio.google.com/docs/terms#unpaid-services)
- GitHub Actions, if you choose to run the scheduled workflow there.

## Deleting Data and Revoking Access

You can stop future access by deleting the configured GitHub Actions secrets, deleting local environment files, or revoking the Pinterest and Evernote tokens in those services.

You can delete generated Evernote notes from your Evernote account. You can delete sync state by removing `state/state.json`, GitHub Actions cache entries, and uploaded state artifacts.

## Contact

For questions or issues, use the GitHub repository:

https://github.com/vitaly-zdanevich/pinterest-saves-to-evernote
